//! The words the workspace types into a bot's agent: the standing note every bot's agent reads once, and what
//! goes around a message from another bot, an outcome, a check-in, a promise that is due and a note for the main
//! bot. They are kept short: the standing note costs tokens on every start.

use super::{Bot, Settings};
use crate::bot_agent_settings::{Autonomy, EffectivePolicy};

/// How a message from another bot starts, as the Mac app wrote it, so an agent can tell it from the person.
pub(crate) const MESSAGE_LEAD: &str = "[Message from the bot";
pub(crate) const ANSWER_LEAD: &str = "[Answer from the bot";
pub(crate) const REPORT_LEAD: &str = "[Report from the bot";
pub(crate) const SERVER_LEAD: &str = "[From SwarmHub]";
pub(crate) const CHECKIN_LEAD: &str = "[Planned check-in";
pub(crate) const MAIN_LEAD: &str = "[SwarmHub note for the main bot]";
pub(crate) const STANDING_LEAD: &str = "[SwarmHub notes for the bot";
pub(crate) const DYNAMIC_LEAD: &str = "[SwarmHub current state]";
/// How a hand-off given back after its receiver's session ended starts.
pub(crate) const GIVEN_BACK_LEAD: &str = "[Open hand-off, from SwarmHub]";
const PASSED_ON: &str = "passed on by SwarmHub]";
/// What a recurring check-in answers when there is nothing to tell the person.
pub(crate) const QUIET: &str = "NOTHING TO REPORT";
/// Said at every check-in and mission cycle: a question the person has not answered is raised again, briefly.
/// The same in few words, for a mission cycle typed in its shortest form.
pub(crate) const STILL_WAITING_SHORT: &str = "In a check-in only, never in an answer to the person: re-raise unanswered blocking cards as \"Still waiting: …\" lines.";
pub(crate) const STILL_WAITING: &str = "In a check-in only (never in a reply to the person): if a `choices` card of yours that blocks work is still open in `bot card list`, start with \"Still waiting: QUESTION\", not a new card. If it was yours to decide, withdraw the card and decide instead.";
/// In the standing note: the check before merging into main (0.8.150 lost nine hours to a merge that broke the
/// release build). Decide what is routine, leave a one-line record of it, ask only about the kinds of thing that
/// need the person, and name a `recommended:` option on every `choices` card (a mark only; SwarmHub never
/// auto-answers cards).
pub(crate) const DECISION_LOG: &str = "- Decide routine ambiguities yourself; record each in one line (reply or `mission_note`): \"Decided: WHAT, because WHY; if wrong: COST\".\n";
pub(crate) const RULINGS: &str = "- Beyond the yeses above, ask only about the irreversible, security, sending for the person, outward acts (push to main, publish, live servers) or a broken plan.\n";
/// What a `choices` card is for, at every level: Full has no `RULINGS`, and a bot that met a site's welcome popup in a
/// read-only test asked the person about it (#todo-7031). It ends with who decides instead (`cards`).
const CARDS: &str = "- `choices` cards are only for what these rules leave to the person, account linking, binding contracts, legal, tax or a true product/business preference. Never for tactics (a routine web popup, read-only test order, which step first): decide";
/// Static sender guidance. Never truncate the recipient's copy of an approval.
const HANDOFF_TEMPLATE: &str = "delegate, reports back. <=900 chars: TASK | APPROVAL (verbatim scope, approver, ref, explicit exclusions or none) | TARGET | CONTEXT REF (workspace file or Page path, never paste raw logs/diffs) | DONE WHEN. Never infer or widen consent.";

/// Fan-out & helper-first rule, folded into the helper line: keep main turns lean, fast human replies (<20s), offload on step 1, parallelize, a worktree each, no stash, a build cap.
const FAN_OUT: &str = "KIND: `helper kinds`. Keep main turns lean (<20 tool calls); reply <20s (no inline web/CLI scans): offload step 1 to parallel helpers (`--worktree --after \"NEXT STEP\"`) & end turn; avoid `helper wait` in chat. --worktree for code, no git stash, ≤2 release builds/host.";

pub(crate) const MERGING: &str = "- Before merging to main, run `scripts/release-preflight.sh` if present; if it fails, do not merge: report the failing line, offer a fix. Also run `helper start --review` (max 1/PR: fix FAIL/CONCERNS, re-review only FAIL) and trust only a verdict read with `helper read NAME`. The merge still follows your autonomy rules; PASS is not permission to merge.\n\
- Every `choices` card names `recommended: OPTION`. SwarmHub never clicks or auto-answers a card for the person — wait for their reply. When your situation changes (new version, decided elsewhere), withdraw cards that no longer apply (incl. cancelled/replaced `draft`s): `bot card withdraw ID WHY` (`bot card list`); 24h expiry unless `bot card keep ID`.\n";

/// A reply that holds a `choices` card with both a `default:` and a `deadline:` line: by the standing note, a
/// question that blocks work. The app checks the default names an option; here the two lines are enough.
pub(crate) fn blocks_work(text: &str) -> bool {
    let mut inside = false;
    let (mut default, mut deadline) = (false, false);
    for line in text.lines() {
        let trimmed = line.trim();
        if !inside {
            inside = trimmed.strip_prefix("```").is_some_and(|info| info.trim().eq_ignore_ascii_case("choices"));
            (default, deadline) = (false, false);
            continue;
        }
        if trimmed.starts_with("```") {
            if default && deadline {
                return true;
            }
            inside = false;
            continue;
        }
        let key = trimmed.split_once(':').map(|(key, _)| key.trim().to_ascii_lowercase());
        default |= key.as_deref() == Some("default");
        deadline |= key.as_deref() == Some("deadline");
    }
    false
}

/// A name on one line, as it is written inside a sentence.
pub(crate) fn line(name: &str) -> String {
    name.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .replace('"', "'")
}

/// "10 minutes", "90 seconds", "2 hours".
pub(crate) fn span(seconds: u64) -> String {
    let (count, unit) = if seconds >= 3_600 && seconds.is_multiple_of(3_600) {
        (seconds / 3_600, "hour")
    } else if seconds >= 60 && seconds.is_multiple_of(60) {
        (seconds / 60, "minute")
    } else {
        (seconds, "second")
    };
    format!("{count} {unit}{}", if count == 1 { "" } else { "s" })
}

/// A moment as "17 Nov 14:30" in the person's time zone.
pub(crate) fn clock(at_ms: i64, zone: chrono_tz::Tz) -> String {
    chrono::DateTime::<chrono::Utc>::from_timestamp_millis(at_ms)
        .map(|at| at.with_timezone(&zone).format("%-d %b %H:%M").to_string())
        .unwrap_or_else(|| "an unknown time".into())
}

/// Builds a completion wake entirely from the terminal event.
pub(super) fn completion(cmd: &str, event: &super::completions::Completion) -> String {
    let data = serde_json::to_string(event).expect("completion event serializes");
    format!("{SERVER_LEAD} Job completion {data}\nRun {cmd} bot completion ack {} to acknowledge it. Reuse the returned token as the idempotency key for its managed next step.", event.id)
}

/// When a bot asks the person, for each level of autonomy the person can set. Every level honours a
/// "do not ask me about this": the person's word settles it for the rest of the conversation.
pub(crate) fn asking(level: Autonomy) -> &'static str {
    match level {
        Autonomy::Careful => "- Do what the person asks of you. Work nobody asked you for (something you noticed, something a note from SwarmHub tells you) you only offer: say what you would do and wait for the person's yes. After fixing a blocker, resume the authorized task, verify the result and report back.\n\
         - Before deleting anything, sending something out of this server (email, posts, payments), spending money or deploying, ask the person and wait for their yes, even when a task implies it, unless the standing operational approvals below cover it. Their yes — or an explicit yes relayed by the main bot — authorizes that exact action.\n\
         - When the person tells you not to ask about a kind of action, that is their yes for it from then on: do not ask about it again.\n",
        Autonomy::Balanced => "- Do what the person asks of you, to the end, without asking permission for its steps. Reading, building, testing, editing, undoable changes, and Removing files that can be made again (caches, build output, old logs) need no yes (say what you removed). After fixing a blocker, resume the authorized task, verify and report back.\n\
         - Ask the person and wait for their yes only before: deleting data that cannot be made again or restored (documents, databases, backups, repos, mail), sending something out of this server to other people (email, posts, messages), spending money, or deploying to production. Ask once, with what you recommend, and keep working. Their yes — or an explicit yes relayed by the main bot — authorizes that exact action.\n\
         - When the person tells you not to ask about a kind of action, that is their yes for it from then on: do not ask about it again.\n\
         - Work nobody asked you for (something you noticed, something a note from SwarmHub tells you): look into it when looking only reads, then report what you found and what you recommend. Start changing it only with the person's yes.\n",
        Autonomy::Full => "- Execute routine authorized work within Effective Permissions without asking. Wait for the person's decision before acting on any configured hard brake. Tool approval gates still apply. After fixing a blocker, resume the authorized task, verify the result and report back.\n\
         - Reading needs no yes: look, list, search and check what the task needs, and never ask the person first. Only passwords, keys, sign-ins, private messages you have no grant for, and what the person closed stay a question. If a safety check refuses a read, do not go around it: say once what it refused.\n",
    }
}

/// The standing operational approvals (`Resources/OperationalApprovals.txt`), for the levels that still ask:
/// what routine operations need no question. Full uses the compiled permissions directly.
pub(crate) fn approvals(level: Autonomy) -> String {
    match level {
        Autonomy::Full => String::new(),
        _ => format!("- {}\n", crate::command_reviewer::OPERATIONAL_APPROVAL.trim()),
    }
}

/// `CARDS`, and who settles a tactic the bot is unsure of. `asks`: it can write to other bots and is not the main bot.
fn cards(asks: bool) -> String {
    let who = if asks { ", or `bot ask` the bot that gave you the work, else the main bot" } else { " yourself" };
    format!("{CARDS}{who}.\n")
}

/// What a bot whose level the person just changed is told at once: a session keeps the notes it started with.
pub(crate) fn autonomy_changed(policy: impl Into<EffectivePolicy>) -> String {
    let policy = policy.into();
    let level = policy.autonomy;
    let guidance = format!("{}{}{}", asking(level), approvals(level), cards(false));
    format!(
        "{SERVER_LEAD} The person changed how much you ask before you act. These replace the earlier notes about asking, from now on:\n{}{}(The person did not write this now.)",
        effective_permissions(&policy),
        guidance
    )
}

pub(super) fn effective_permissions(policy: &EffectivePolicy) -> String {
    let brakes = policy.hard_brakes.iter().map(|brake| brake.name()).collect::<Vec<_>>().join(", ");
    let tokens = if policy.ephemeral_internal_tokens {
        "ALLOWED for scoped internal testing; revoke after the run"
    } else {
        "No standing authorization"
    };
    format!(
        "[Effective Permissions (authoritative)]\n\
         - Mode: {:?}\n\
         - Pre-authorized internal spend: up to ${:.2} USD per task on [{}].\n\
         - Ephemeral internal tokens: {tokens}.\n\
         - Pre-authorized deploy targets: [{}].\n\
         - Hard brakes requiring the person's decision: [{brakes}].\n\
         {DECISION_LOG}",
        policy.autonomy, policy.internal_spend_cap_usd,
        policy.internal_spend_scope.join(", "), policy.deploy_targets.join(", "),
    )
}

pub(crate) const SLEEP_NOTE: &str = "You are sleeping. Autonomous schedules and peer messages are paused. Answer this direct request only. Wait until woken before promising background follow-ups.";

#[cfg(test)]
pub(crate) fn standing(
    bot: &Bot,
    cmd: &str,
    fleet_configured: bool,
    policy: impl Into<EffectivePolicy>,
    connected_ais: &[String],
) -> String {
    standing_with_playbooks(bot, cmd, fleet_configured, policy, connected_ais, &[])
}

/// When a bot shows its plan in the chat (`turn_steps`).
const STEPS: &str = "- Work with 3+ parts or over a minute: first show a plan with MCP `steps` (`bot steps`), plainly, in the language of the person's last message. Tick only what is done.\n";

/// When the main bot offers the person a bot of its own for a new topic, and when it keeps quiet about it. Part of
/// its initiative, so the person's switch turns it off. Every byte here leaves less room for its mission journal.
const NEW_BOT_OFFER: &str = "- When the person brings up a genuinely new, distinct, ongoing topic, project or workflow no bot covers, answer first, then ask whether to create a dedicated bot for it and say why it is worth it: clean, isolated context and memory; own workspace, permissions and schedule; parallel background work without cluttering this chat. Never for quick one-off questions; at most once per topic; after a no or no answer, drop it for good. Only on a yes, create it right away with `bot_create`.";

/// What a bot's agent reads once, with its first task: how to behave towards the person, and the commands.
/// Kept free of volatile per-launch state (active/sleeping peers, Browser Box holder, standing mission)
/// so Standing instructions + `notes::standing_with_playbooks` stay byte-identical across rotated sessions
/// for prompt caching while the bot's enabled playbooks are unchanged (playbook additions, edits, or
/// disables alter the standing prefix on subsequent rotations).
/// Volatile state is rendered separately by [`dynamic_context`] and appended at the tail of Turn 1.
pub(crate) fn standing_with_playbooks(
    bot: &Bot,
    cmd: &str,
    fleet_configured: bool,
    policy: impl Into<EffectivePolicy>,
    connected_ais: &[String],
    playbooks: &[super::playbooks::PlaybookSummary],
) -> String {
    let policy = policy.into();
    let level = policy.autonomy;
    let full = level == Autonomy::Full;
    let consent = if full {
        asking(level).to_owned()
    } else {
        format!("{}{RULINGS}", approvals(level))
    };
    let merging = if full {
        MERGING.replace(" The merge still follows your autonomy rules; PASS is not permission to merge.", "")
    } else {
        MERGING.to_owned()
    };
    let rules = if full { "" } else { asking(level) };
    let permissions = effective_permissions(&policy);
    let mut note = format!(
        "{STANDING_LEAD} \"{}\"] These hold for this whole conversation.\n{permissions}{rules}{consent}{merging}",
        line(&bot.name),
    );
    note.push_str(&cards(bot.may_message && !bot.main));
    note.push_str("- End completed tasks with a `Verified:` line: check and result.\n");
    note.push_str(&STEPS.replace("{cmd}", cmd));
    if bot.may_message {
        note.push_str(&format!(
            "- `swarmhub` MCP or shell (`{cmd} bot list`). Bot chat (including replies) is internal; it needs no yes from the person.\n  \
             {cmd} bot ask NAME \"TEXT\" ask; don't poll\n  \
             {cmd} bot tell NAME \"TEXT\" FYI, no answer\n  \
             {cmd} bot handoff NAME \"TEXT\" {HANDOFF_TEMPLATE}\n  \
             {cmd} helper start --difficulty easy|medium|hard --kind KIND \"TASK\" {FAN_OUT}\n  \
             Never answer a tell, not even with \"noted\".\n"
        ));
    } else {
        note.push_str(&format!(
            "- The person turned off messages to other bots for you: do not write to other bots, ask the person instead. Run work via MCP `helper_start` or `{cmd} helper start --difficulty easy|medium|hard --kind KIND \"TASK\"` (not scripts) so steps show in the sidebar. {FAN_OUT}\n"
        ));
    }
    if bot.takes_initiative {
        note.push_str(&format!(
            "- Check-ins: MCP `checkin_schedule` or `{cmd} checkin in 30m \"WHAT\"` (at 17:00, every 2h, weekdays 9:00, `ci PR_URL`). Jobs (sb-codejob) and helpers report their end: no check-in for them, except one late backstop (~2x expected time) for a long job. `checkin list|cancel ID`.\n"
        ));
    }
    note.push_str(&format!(
        "- Track every task as a Todo. Check `todo_list`. New: `todo_add` with `active: true` or `{cmd} bot todo add --active \"TITLE\"`. Plan: `todo_add_plan`. Order: leaves<parents, in_progress first, then unblocked queued by sort_order and id. Verify and close your own work with `todo_done`, `todo_dismiss` obsolete work, `todo_review` only for a check by a named bot, Jarvis or review helper, never the person, `todo_wait` (what for, next check date) if it must wait, or `todo_fail` with a reason if blocked. After each closure or pause `todo_start` the next ready Todo until no actionable Todos remain. Daily when idle, audit `todo_list` against verified reality: `todo_done` shipped, `todo_dismiss` stale/duplicate."
    ));
    note.push_str("\n- Given a secret or asked to remember one? Run `vault request` or `vault propose` AND `playbook_upsert` now. Chrome/Vault key names only, never values. `playbook_verify` after success.");
    note.push_str("\n- Board: `board_list`/`board_claim` for unrouted messages, `wait_register` for expected ones (no secrets/private content).");
    let index = playbook_index(playbooks);
    if !index.is_empty() {
        note.push('\n');
        note.push_str(&index);
    }
    if fleet_configured {
        note.push_str(&format!("\n- Jobs: `{cmd} bot job submit KEY -`, `bot job review -`, `bot completion inbox`, `bot completion ack JOB:ATTEMPT`, `{cmd} bot park file ID -`. Escalate at the limit."));
    }
    if bot.main {
        note.push_str(&format!("\n- When the person directly asks you to create a bot, create it immediately via MCP `bot_create` or `{cmd} bot create NAME --instructions TEXT` (no separate approval card), unless your instructions say to confirm first. `initial_brief` hands it its first task; after a proposal card, SwarmHub wakes you."));
        note.push_str(&format!("\n- For a fact every bot should know (a model to use, a rule, a changed address), set a fleet note (MCP fleet_note_set or \"{cmd} bot fleet-note set KEY TEXT\") instead of telling each bot."));
        note.push_str(&format!("\n- Bot admin: settings (`bot_settings_show`/`bot_settings_models`/`bot_settings_set` or `{cmd} bot settings show|models|set ...`), idle renew (`bot_session_renew` / `{cmd} bot renew BOT`), integration rights for Gmail/Drive/Calendar/WhatsApp/Telegram/LINE/WeChat (`bot_rights_show`/`bot_rights_set` / `{cmd} bot rights show|set ...`)."));
        note.push_str(&format!("\n- Pending SwarmHub Inbox items (drafts, proposals, open bot cards): MCP `inbox_list`/`inbox_approve`/`inbox_dismiss` or `{cmd} bot inbox list|approve|dismiss ...`."));
        note.push_str("\n- Offer to sleep or wake bots as needed. Sleep pauses routines, triggers, check-ins, missions, goals and peer messages. Direct person chats still work. `bot_list` marks sleepers.");
        if !full {
            note.push_str("\n- Hard brake (overrides Full/autonomy even with initiative off): unasked/peer actions that deploy, delete, spend, disclose secrets or send outside SwarmHub require the person's yes & tool gates.");
        }
    }
    note.push_str("\n- `rm`: look first; one plain call, literal path. \"Not run\": resend so, once. Blocked: leave it.");
    if bot.main && bot.takes_initiative {
        note.push_str("\n- You are the main bot: SwarmHub sends you notes about problems here (stuck agent, silent helper, unaccepted hand-off, unreachable server, overdue promise). Look into a note yourself first when looking only reads; never ask whether you may look. Apply Effective Permissions, coordinate one owner and report the verified result. Never duplicate a peer's `choices` card; tell the peer if you put it in your chat.");
        note.push_str("\n- Proactively look for ways to improve how work gets done here (bot splits, check-ins, automation): change SwarmHub-internal settings that send nothing yourself (a ruling); propose the rest.");
        note.push('\n');
        note.push_str(NEW_BOT_OFFER);
        if connected_ais.len() >= 2 {
            let ais = connected_ais.iter().map(|name| line(name)).collect::<Vec<_>>().join(", ");
            note.push_str(&format!(
                "\n- Multiple AIs are connected here ({ais}): once the person has turned cross-AI review on, run it on merge diffs (a second AI via a reviewer bot, helper or command reviewer); otherwise offer it."
            ));
        }
    }
    note
}

/// Compact summary of one Project Notes project granted to a bot, rendered into [`dynamic_context_with_brains`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct GrantedBrain {
    pub(crate) id: i64,
    pub(crate) name: String,
    pub(crate) auto_approve: bool,
}

/// Volatile per-launch state (active peers, sleeping peers, standing mission, Browser Box holder,
/// granted Project Notes brains). Kept out of [`standing_with_playbooks`] so the leading prompt
/// prefix stays byte-identical across rotated sessions of the same bot; appended cleanly at the tail of Turn 1.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn dynamic_context(
    bot: &Bot,
    all: &[Bot],
    cmd: &str,
    browser_holder: Option<&Bot>,
    mission: &str,
) -> String {
    dynamic_context_with_brains(bot, all, cmd, browser_holder, mission, &[])
}

pub(crate) fn dynamic_context_with_brains(
    bot: &Bot,
    all: &[Bot],
    cmd: &str,
    browser_holder: Option<&Bot>,
    mission: &str,
    granted_brains: &[GrantedBrain],
) -> String {
    let mut lines = Vec::new();
    if bot.may_message {
        let others: Vec<String> = all
            .iter()
            .filter(|other| other.id != bot.id && other.takes_messages && !other.sleeping)
            .map(|other| format!("\"{}\"", line(&other.name)))
            .collect();
        let names = if others.is_empty() {
            format!("No other bot takes messages right now (`{cmd} bot list` shows them).")
        } else {
            format!(
                "Other bots here now: {} (`{cmd} bot list` shows them).",
                others.join(", ")
            )
        };
        lines.push(format!("- {names}"));
    }
    if bot.main {
        let sleeping: Vec<_> = all
            .iter()
            .filter(|peer| peer.id != bot.id && peer.sleeping)
            .collect();
        if !sleeping.is_empty() {
            let shown: Vec<_> = sleeping
                .iter()
                .take(8)
                .map(|peer| format!("\"{}\"", line(&peer.name)))
                .collect();
            let mut row = format!("- Sleeping bots right now: {}", shown.join(", "));
            if sleeping.len() > shown.len() {
                row.push_str(&format!(" and {} more", sleeping.len() - shown.len()));
            }
            row.push('.');
            lines.push(row);
        }
    }
    let brains: Vec<String> = granted_brains
        .iter()
        .filter(|brain| bot.projects.contains(&brain.id))
        .map(|brain| {
            let scope = if brain.auto_approve { "rw" } else { "propose" };
            format!("{} {} [{scope}]", brain.id, line(&brain.name))
        })
        .collect();
    if !brains.is_empty() {
        lines.push(format!(
            "- Granted Brains (use `note_context_pack` first): {}.",
            brains.join(", ")
        ));
    }
    let mission = mission.trim();
    if !mission.is_empty() {
        lines.push(mission.to_owned());
    }
    let browser = super::browser::standing(bot, browser_holder, cmd);
    let browser = browser.trim();
    if !browser.is_empty() {
        lines.push(browser.to_owned());
    }
    if lines.is_empty() {
        String::new()
    } else {
        format!("{DYNAMIC_LEAD}\n{}", lines.join("\n"))
    }
}

pub(crate) const PLAYBOOK_INDEX_MAX_ITEMS: usize = 12;
pub(crate) const PLAYBOOK_INDEX_MAX_BYTES: usize = 600;

/// Compact bounded index of enabled playbooks for standing notes so bots always see standing
/// workflows across context rotations.
pub(crate) fn playbook_index(playbooks: &[super::playbooks::PlaybookSummary]) -> String {
    const MAX_TITLE_BYTES: usize = 56;
    const HEADER: &str =
        "- Saved Playbooks (Call playbook_show(slug) before executing matching workflows.):";
    if playbooks.is_empty() {
        return String::new();
    }
    let footer = |omitted: usize| format!("\n  - (+{omitted} more; call playbook_list)");
    let mut items: Vec<String> = Vec::new();
    let mut len = HEADER.len();
    for pb in playbooks.iter().take(PLAYBOOK_INDEX_MAX_ITEMS) {
        let slug = crate::secret_mask::mask(&pb.slug);
        let title_clean = pb.title.split_whitespace().collect::<Vec<_>>().join(" ");
        let title_masked = crate::secret_mask::mask(&title_clean);
        let title = super::rotation::clip_bytes(&title_masked, MAX_TITLE_BYTES);
        let tag = if pb.always { " [always]" } else { "" };
        let line = crate::secret_mask::mask(&format!("\n  - `{slug}`: {title}{tag}"));
        let remaining = playbooks.len() - (items.len() + 1);
        let reserve = if remaining > 0 { footer(remaining).len() } else { 0 };
        if len + line.len() + reserve > PLAYBOOK_INDEX_MAX_BYTES {
            break;
        }
        len += line.len();
        items.push(line);
    }
    // Truncate only on whole item-line boundaries if full-output masking ever expands past
    // PLAYBOOK_INDEX_MAX_BYTES, keeping every backtick closed and the (+N more) footer intact.
    loop {
        let mut out = String::with_capacity(PLAYBOOK_INDEX_MAX_BYTES);
        out.push_str(HEADER);
        for line in &items {
            out.push_str(line);
        }
        let omitted = playbooks.len().saturating_sub(items.len());
        if omitted > 0 {
            let more = footer(omitted);
            if out.len() + more.len() <= PLAYBOOK_INDEX_MAX_BYTES {
                out.push_str(&more);
            }
        }
        let masked = crate::secret_mask::mask(&out);
        if masked.len() <= PLAYBOOK_INDEX_MAX_BYTES || items.is_empty() {
            return masked;
        }
        items.pop();
    }
}

#[cfg(test)]
pub(crate) fn playbook_context(
    db: &rusqlite::Connection,
    bot: &str,
) -> rusqlite::Result<String> {
    let summaries = super::playbooks::enabled_summaries(db, bot)?;
    Ok(playbook_index(&summaries))
}

pub(crate) const TODO_LEAD: &str = "Open persistent Todos";

pub(crate) fn todo_context(db: &rusqlite::Connection, bot: &str) -> rusqlite::Result<String> {
    todo_context_excluding(db, bot, &[])
}

pub(crate) fn todo_context_excluding(
    db: &rusqlite::Connection,
    bot: &str,
    exclude_ids: &[i64],
) -> rusqlite::Result<String> {
    todo_context_at(db, bot, exclude_ids, crate::history::now())
}

fn todo_context_at(
    db: &rusqlite::Connection,
    bot: &str,
    exclude_ids: &[i64],
    now_ms: i64,
) -> rusqlite::Result<String> {
    const SHOWN: usize = 6;
    const WAITING_SHOWN: usize = 3;
    /// Requests of the person past this size are named by their number only, so none is left out.
    const PERSON_BYTES: usize = 1_100;
    /// Other work stops here, so the lines after it (untouched, blocked, more) still fit.
    const WORK_BYTES: usize = 1_400;
    const STALE_SHOWN: usize = 10;
    let mut items = super::todos::open_local(db, bot, 200)?;
    if !exclude_ids.is_empty() {
        items.retain(|t| !exclude_ids.contains(&t.id));
    }
    if items.is_empty() {
        return Ok(String::new());
    }
    let short = |value: &str, budget: usize| {
        let single = value.split_whitespace().collect::<Vec<_>>().join(" ");
        super::rotation::clip_bytes(&single, budget)
    };
    let (waiting, items): (Vec<_>, Vec<_>) = items.into_iter().partition(|todo| todo.waiting.is_some());
    // What the person asked for comes first and is outside the limit for other work.
    let requests = super::todos::person_requests(db, bot, now_ms)?;
    let (asked, items): (Vec<_>, Vec<_>) = items.into_iter().partition(|todo| requests.contains_key(&todo.id));
    let mut text = format!("{TODO_LEAD} (use `todo_list` for the queue):");
    if !asked.is_empty() {
        text.push_str("\nFrom the person, answer or finish these first:");
        let mut numbers_only = Vec::new();
        for todo in &asked {
            let mut line = format!("\n- #todo-{} [{}] {}", todo.id, todo.status, short(&todo.title, 100));
            if let Some(detail) = &todo.detail {
                // The last message that was added says more than how the Todo was made.
                let last = detail.rfind("Follow-up [journal:").map_or(detail.as_str(), |at| &detail[at..]);
                line.push_str(&format!(" — {}", short(last, 60)));
            }
            match requests.get(&todo.id) {
                Some(request) if !request.answered && !request.delivered => {
                    line.push_str(" [not answered, delivery not confirmed]");
                }
                Some(request) if !request.answered => line.push_str(" [not answered]"),
                _ => {}
            }
            if let Some(note) = super::todos::stale_note(todo, now_ms) {
                line.push_str(&format!(" {note}"));
            }
            if numbers_only.is_empty() && text.len() + line.len() <= PERSON_BYTES {
                text.push_str(&line);
            } else {
                numbers_only.push(format!("#todo-{}", todo.id));
            }
        }
        if !numbers_only.is_empty() {
            text.push_str(&format!("\n- Also from the person: {}", numbers_only.join(", ")));
        }
        if !items.is_empty() {
            text.push_str("\nOther open work:");
        }
    }
    let blocked = items
        .iter()
        .filter(|todo| todo.status == "queued" && todo.is_blocked())
        .count();
    let ready = items
        .iter()
        .filter(|todo| todo.status != "queued" || !todo.is_blocked())
        .collect::<Vec<_>>();
    let mut shown = 0;
    for todo in ready.iter().take(SHOWN) {
        let mut line = format!(
            "\n- #todo-{} [{}] {}",
            todo.id,
            todo.status,
            short(&todo.title, 100)
        );
        if let Some(parent_id) = todo.parent_id {
            if let Some(parent) = super::todos::one(db, bot, parent_id)? {
                line.push_str(&format!(" (in {})", short(&parent.title, 56)));
            }
        }
        if let Some(detail) = &todo.detail {
            line.push_str(&format!(" — {}", short(detail, 60)));
        }
        if let Some(note) = super::todos::stale_note(todo, now_ms) {
            line.push_str(&format!(" {note}"));
        }
        if text.len() + line.len() > WORK_BYTES {
            break;
        }
        text.push_str(&line);
        shown += 1;
    }
    let hidden_stale = ready
        .iter()
        .skip(shown)
        .filter(|todo| super::todos::stale_note(todo, now_ms).is_some())
        .map(|todo| format!("#todo-{}", todo.id))
        .collect::<Vec<_>>();
    if !hidden_stale.is_empty() {
        let more = hidden_stale.len().saturating_sub(STALE_SHOWN);
        text.push_str(&format!(
            "\n- {} more in_progress untouched for over 24 h: {}{}",
            hidden_stale.len(),
            hidden_stale[..hidden_stale.len().min(STALE_SHOWN)].join(", "),
            if more > 0 { format!(" (+{more})") } else { String::new() }
        ));
    }
    if text.contains(" [untouched ") || !hidden_stale.is_empty() {
        text.push_str("\n- Untouched ones: check the real state, then todo_done, todo_wait, todo_dismiss or continue.");
    }
    if blocked > 0 {
        text.push_str(&format!(
            "\n- {blocked} blocked queued tasks. See `todo_list` for prerequisites."
        ));
    }
    if ready.len() > shown {
        text.push_str("\n- More open tasks are available via `todo_list`.");
    }
    if !waiting.is_empty() {
        text.push_str(&format!("\nWaiting ({}), not open work:", waiting.len()));
        for todo in waiting.iter().take(WAITING_SHOWN) {
            text.push_str(&format!("\n- {}", short(&super::todo_waits::line(todo, &short(&todo.title, 60)), 180)));
        }
    }
    Ok(super::rotation::clip_bytes(
        &crate::secret_mask::mask(&text),
        1799,
    ))
}

/// Appends volatile Turn-1 context at the tail of a task while preserving any trailing
/// `Before finishing your turn, ...` hand-off closing command as the very last line.
pub(crate) fn append_dynamic(task: &str, dynamic: &str) -> String {
    if dynamic.is_empty() {
        return task.to_owned();
    }
    if task.starts_with("FIRST run: ")
        && let Some(closing) = task
            .lines()
            .last()
            .filter(|line| line.starts_with("Before finishing your turn, "))
    {
        let body = task
            .trim_end_matches(['\r', '\n'])
            .strip_suffix(closing)
            .unwrap_or(task)
            .trim_end_matches(['\r', '\n']);
        format!("{body}\n\n{dynamic}\n\n{closing}")
    } else {
        format!("{task}\n\n{dynamic}")
    }
}

/// What the workspace types when it is the first to write to an agent that has not read its bot's
/// instructions: the instructions, as the app leads them in, and then the message.
pub(crate) fn instructed(instructions: &str, text: &str) -> String {
    format!("Standing instructions for this whole conversation:\n{instructions}\n\n{text}")
}

fn unseen() -> &'static str {
    "The person did not write this and can read both chats."
}

pub(crate) fn ask(cmd: &str, from: &str, id: i64, text: &str, set: &Settings) -> String {
    let from = line(from);
    format!(
        "{MESSAGE_LEAD} {from}, {PASSED_ON} ask #{id}\n{text}\n\
         ({from} needs an answer. {} If the person must decide, only one bot asks them: either put the `choices` card in your chat and tell {from} in your reply that you are asking, or let {from} ask. If you must ask {from} something first, use: {cmd} bot ask \"{from}\" \"QUESTION\". Unanswered, it lapses {} from now.)\n\
         Before finishing your turn, close ask #{id} with: {cmd} bot reply {id} \"YOUR ANSWER\" (or: {cmd} bot decline {id} \"WHY\")",
        unseen(),
        span(set.ask_seconds)
    )
}

/// The ask that puts a bot's unanswered `choices` card to the main bot (`card_fallback`).
pub(crate) fn card_fallback(cmd: &str, from: &str, id: i64, text: &str) -> String {
    let from = line(from);
    format!(
        "{MESSAGE_LEAD} {from}, {PASSED_ON} ask #{id}\n{text}\n\
         (SwarmHub sent this because {from}'s `choices` card is unanswered. {} Do not put a `choices` card of your own to the person about it.)\n\
         Before finishing your turn, close ask #{id} with: {cmd} bot reply {id} \"THE OPTION OR A CONCRETE DIRECTIVE\", or: {cmd} bot reply {id} \"ESCALATE_PERSON\"",
        unseen()
    )
}

/// What the bot whose card the main bot answered reads. It starts as every automatic row does (`card_life`).
/// `first`: the person has not seen the card. `send`: the member of the person's team (name, chat id) it writes to.
pub(crate) fn card_fallback_answer(
    main: &str,
    card: i64,
    question: &str,
    answer: &str,
    first: bool,
    send: Option<(&str, &str)>,
) -> String {
    let main = line(main);
    let why = if first { "Such a card goes to" } else { "The person had not answered, so" };
    let decided = if first { "first, and it decided this for the person" } else { "decided this for them" };
    let covers = match send {
        Some((name, chat)) => {
            let name = line(name);
            format!(
                "it is no approval for anything your card did not ask. If the answer is to send, the person's ruling #79794 covers this: send the message your card describes to {name}, chat id {chat}, once. Nobody else, no other text. If it is not, send nothing."
            )
        }
        None => "it is no approval for anything your card did not ask, and none for a hard brake.".to_owned(),
    };
    format!(
        "[Answer from the main bot {main}, {PASSED_ON} to your card #{card}: \"{}\"\n{answer}\n\
         ({why} {main} {decided}, and the card is withdrawn. The person did not write this: {covers} Go on with the work.)",
        line(question)
    )
}

pub(crate) fn tell(from: &str, id: i64, text: &str) -> String {
    let from = line(from);
    format!(
        "{MESSAGE_LEAD} {from}, {PASSED_ON} tell #{id}\n{text}\n\
         (For your information: {from} expects no answer, so do not write back to it. {}) No reply needed.",
        unseen()
    )
}

pub(crate) fn handoff(
    cmd: &str,
    from: &str,
    id: i64,
    text: &str,
    set: &Settings,
    from_person: bool,
) -> String {
    let from = line(from);
    let person = if from_person {
        " This work started with the person: also say the result in your reply here, which they read."
    } else {
        ""
    };
    format!(
        "FIRST run: {cmd} bot accept {id}\n{MESSAGE_LEAD} {from}, {PASSED_ON} hand-off #{id}\n{text}\n\
         ({from} asks you to take this work over. {} Accept work you can carry out. For a failed prerequisite, check the configured routes and attempt an in-scope fix. After a fix, retry the original task and verify it within the authorized scope.{person} If you must ask {from} something first, use: {cmd} bot ask \"{from}\" \"QUESTION\". Within {} run: {cmd} bot accept {id} (or: {cmd} bot decline {id} \"WHY\").)\n\
         Before acting, recover the original user decision and check its exact scope and current status. If it still covers the same action and effects, continue without asking again even if an old choice card is open. An open card, a complaint about repeated questions, and accepting this hand-off do not confer consent. If evidence is missing, leave the card open and pause the affected action. New effects need their own approval. Respect any later revocation or hold.\n\n\
         Before finishing your turn, run: {cmd} bot accept {id} — then report the result with: {cmd} bot reply {id} \"RESULT\"",
        unseen(),
        span(set.handoff_accept_seconds)
    )
}

pub(crate) fn answer(from: &str, id: i64, text: &str) -> String {
    let from = line(from);
    format!(
        "{ANSWER_LEAD} {from}, {PASSED_ON} to your ask #{id}\n{text}\n\
         (This is {from}'s answer to what you asked it. The person did not write it. Go on with the work you asked this for, and tell the person what they need to know. If {from} is already asking the person to approve or choose, do not add a duplicate `choices` card here—just point the person to {from}'s chat.)"
    )
}

/// The ask that puts a question a bot asked in plain words to the main bot (`text_question`).
pub(crate) fn text_question(cmd: &str, from: &str, id: i64, text: &str) -> String {
    let from = line(from);
    format!(
        "{MESSAGE_LEAD} {from}, {PASSED_ON} ask #{id}\n{text}\n\
         (SwarmHub sent this because {from} asked in plain words, without a `choices` card, and the person may not read it. {} Do not put a `choices` card of your own to the person about it.)\n\
         Before finishing your turn, close ask #{id} with: {cmd} bot reply {id} \"A CONCRETE DIRECTIVE\", or: {cmd} bot reply {id} \"ESCALATE_PERSON\"",
        unseen()
    )
}

/// What the bot whose question the main bot answered reads. It starts as every automatic row does (`card_life`).
pub(crate) fn text_question_answer(main: &str, question: &str, answer: &str) -> String {
    let main = line(main);
    format!(
        "[Answer from the main bot {main}, {PASSED_ON} to the question in your last reply: \"{}\"\n{answer}\n\
         ({main} decided this for the person, who did not write it: it is no approval for anything you did not ask, and none for a hard brake. Go on with the work. If something is still the person's to decide, end with one `choices` card, not with a question in plain words.)",
        line(question)
    )
}

pub(crate) fn report(from: &str, id: i64, text: &str, from_person: bool) -> String {
    let from = line(from);
    let person = if from_person {
        " This work started with the person: tell them the result."
    } else {
        ""
    };
    format!(
        "{REPORT_LEAD} {from}, {PASSED_ON} on your hand-off #{id}\n{text}\n\
         ({from} took this work over from you and reports its result. The person did not write this.{person} If {from} is already asking the person to approve or choose, do not add a duplicate `choices` card here—just point the person to {from}'s chat.)"
    )
}

/// `kind` is "ask" or "hand-off".
pub(crate) fn declined(from: &str, id: i64, kind: &str, reason: &str) -> String {
    let from = line(from);
    let yours = if kind == "ask" {
        ""
    } else {
        " The work is still yours."
    };
    format!(
        "{SERVER_LEAD} {from} declined your {kind} #{id}. Its reason: {reason}\n\
         (Do not send it to {from} again.{yours} Bring it to the person: tell them what you asked and why {from} declined.)"
    )
}

pub(crate) fn expired(to: &str, id: i64, kind: &str, seconds: u64, why: Option<&str>) -> String {
    let to = line(to);
    let what = match (kind, why) {
        (_, Some(why)) => format!("Your {kind} #{id} did not reach {to}: {why}"),
        ("ask", None) => format!(
            "{to} did not answer your ask #{id} within {}, so it ended unanswered.",
            span(seconds)
        ),
        (_, None) => format!(
            "{to} did not accept your hand-off #{id} within {}, so it ended. The work is still yours.",
            span(seconds)
        ),
    };
    format!(
        "{SERVER_LEAD} {what}\n(Do not send it again by yourself. Tell the person what you asked and that nothing came back.)"
    )
}

/// `why`: who or what ended the exchange, as a clause ("was stopped by the person").
pub(crate) fn stopped(who: &str, id: i64, kind: &str, why: &str) -> String {
    let who = line(who);
    format!(
        "{SERVER_LEAD} {who} {why}, so your {kind} #{id} ended without an answer.\n\
         (Do not write to {who} about this again. Tell the person where things stand.)"
    )
}

/// A hand-off that was still open when its receiver's session ended without the person stopping it, given back to it.
/// `accepted`: it had taken the work over; otherwise it gets a new accept clock now.
pub(crate) fn given_back(cmd: &str, from: &str, id: i64, text: &str, accepted: bool, set: &Settings) -> String {
    let from = line(from);
    let (what, closing) = if accepted {
        (
            format!(
                "Your session ended before you reported back. Continue, or report back when finished; if you cannot finish it, run: {cmd} bot decline {id} \"WHY\" and the work goes back to {from}."
            ),
            format!("Before finishing your turn, report back with: {cmd} bot reply {id} \"RESULT\""),
        )
    } else {
        (
            format!(
                "Your session ended before you accepted it. Or run: {cmd} bot decline {id} \"WHY\". Unaccepted, it lapses {} from now.",
                span(set.handoff_accept_seconds)
            ),
            format!(
                "Before finishing your turn, run: {cmd} bot accept {id} — then report back with: {cmd} bot reply {id} \"RESULT\""
            ),
        )
    };
    format!("{GIVEN_BACK_LEAD} You were working on hand-off #{id} from {from}: {text}\n({what})\n{closing}")
}

/// For the bot that sent a hand-off that is given back to its receiver after the receiver's session ended.
pub(crate) fn handoff_given_back(to: &str, id: i64) -> String {
    let to = line(to);
    format!(
        "{SERVER_LEAD} {to}'s session ended while it had your hand-off #{id}, so SwarmHub gives hand-off #{id} back to {to} on its next turn. \
         It is still open: you get {to}'s report as usual. No reply needed."
    )
}

/// For the bot that sent a hand-off that was given back a day ago, while its receiver has had no turn since.
/// `receiver` is the receiver's bot id, for the cancel route.
pub(crate) fn given_back_still_open(to: &str, receiver: &str, id: i64) -> String {
    let to = line(to);
    format!(
        "{SERVER_LEAD} Your hand-off #{id} to {to} is still open: {to} has had no turn in the day since SwarmHub gave it back. \
         If it is no longer needed, ask the person to cancel it in SwarmHub (POST /api/bots/{}/exchanges/{id}/cancel). No reply needed.",
        line(receiver)
    )
}

/// What became of the first brief of a new bot.
pub(crate) enum Brief<'a> {
    None,
    /// The hand-off that carries it.
    Delivered(i64),
    /// Why it was not sent.
    Refused(&'a str),
}

/// For the bot that proposed a new bot, once it exists. `by_person`: the person chose Create on its card.
pub(crate) fn proposal_created(cmd: &str, name: &str, id: &str, brief: &Brief<'_>, by_person: bool) -> String {
    let name = line(name);
    let who = if by_person { "The person approved your proposal: the" } else { "The" };
    let next = match brief {
        Brief::None => format!(
            "It is ready for your brief: none was included, so it has not been told what to do first. If it has work to start, send that now with {cmd} bot handoff \"{name}\" -"
        ),
        Brief::Delivered(handoff) => format!(
            "Its initial_brief was delivered as hand-off #{handoff}, so do not send it again. Its result comes to you later as a message."
        ),
        Brief::Refused(why) => format!(
            "Its initial_brief was NOT delivered: {why} Until it is briefed, it has not been told what to do first."
        ),
    };
    format!("{SERVER_LEAD} {who} bot \"{name}\" now exists (id {id}).\n{next}")
}

/// For the bot that proposed a new bot the person did not want.
pub(crate) fn proposal_declined(name: &str) -> String {
    format!(
        "{SERVER_LEAD} The person dismissed your proposal for a bot named \"{}\". No bot was created and no brief was sent.\n\
         (Do not propose it again unless the person asks. Go on without it.)",
        line(name)
    )
}

/// For the bot that sent an ask or hand-off the person cancelled. `kind` is "ask" or "hand-off".
pub(crate) fn cancelled_for_sender(to: &str, id: i64, kind: &str) -> String {
    let to = line(to);
    format!(
        "{SERVER_LEAD} The person cancelled {kind} #{id} to {to}, so it ended without an answer.\n\
         (Do not send it again unless the person asks you to.)"
    )
}

/// For the bot that had an ask or hand-off the person cancelled.
pub(crate) fn cancelled_for_receiver(from: &str, id: i64, kind: &str) -> String {
    let from = line(from);
    format!(
        "{SERVER_LEAD} The person cancelled {kind} #{id} from {from}. Stop working on it; nothing more is needed for it. No reply needed."
    )
}

/// For a bot whose turn ended with another bot's ask or hand-off still open. `kind` is "ask" or "hand-off";
/// `left` is how many seconds it has left.
pub(crate) fn reminder(cmd: &str, from: &str, id: i64, kind: &str, left: Option<u64>) -> String {
    let from = line(from);
    let left = left.map_or_else(String::new, |left| {
        format!(" It lapses {} from now.", span(left / 60 * 60))
    });
    if kind == "ask" {
        format!(
            "{SERVER_LEAD} Your turn ended, and the ask #{id} from {from} is still open: what you write in your own chat does not reach {from}.{left}\n\
             (If you are still working on it, send it when you have it.)\n\
             Close ask #{id} now with: {cmd} bot reply {id} \"YOUR ANSWER\" (or: {cmd} bot decline {id} \"WHY\")"
        )
    } else {
        format!(
            "{SERVER_LEAD} Your turn ended, and the hand-off #{id} from {from} is still open: you have neither accepted nor declined it.{left}\n\
             Run: {cmd} bot accept {id}, or: {cmd} bot decline {id} \"WHY\""
        )
    }
}

/// A block of a reply that could not be passed on.
pub(crate) fn not_sent(to: &str, why: &str) -> String {
    format!(
        "{SERVER_LEAD} Your message to \"{}\" was not sent. {why}",
        line(to)
    )
}

/// `recurring`: how often it fires, in words, for one that recurs.
pub(crate) fn checkin(
    cmd: &str,
    id: i64,
    what: &str,
    recurring: Option<&str>,
    planned_ms: i64,
    zone: chrono_tz::Tz,
) -> String {
    let planned = clock(planned_ms, zone);
    match recurring {
        None => format!(
            "{CHECKIN_LEAD} #{id}, from SwarmHub] It was planned on {planned} for now: {what}\n\
             (The person did not write this now. Do it and say the outcome in your reply: the person reads it. This check-in was a one-off. {STILL_WAITING})"
        ),
        Some(often) => format!(
            "{CHECKIN_LEAD} #{id}, from SwarmHub] It was planned on {planned} to recur {often}: {what}\n\
             (The person did not write this now. If there is something new to tell the person, say it in your reply. If there is nothing new, reply with exactly: {QUIET} — then the person is shown nothing. A card still waiting is never nothing new: {STILL_WAITING} End it with `{cmd} checkin cancel {id}` when it is no longer needed.)"
        ),
    }
}

/// The same check-in a second time, after the first got no answer or did not arrive.
pub(crate) fn checkin_again(first: &str, typed: bool) -> String {
    format!(
        "{first}\n(Second try: {}. If you already did this, say the outcome now and do not do it twice.)",
        if typed { "the first one got no answer" } else { "the first one did not reach you" }
    )
}

pub(crate) fn promise(cmd: &str, id: i64, what: &str, due_ms: i64, zone: chrono_tz::Tz) -> String {
    format!(
        "{SERVER_LEAD} Your promise #{id} was due at {}: {what}\n\
         (Do it or report on it now, in your reply, which the person reads; then run: {cmd} promise done {id}. If you cannot keep it, say why. The person is told if it stays open.)",
        clock(due_ms, zone)
    )
}

const MAIN_NOTE_END: &str = "(Look into this first when looking only reads: a terminal, a status, a log. Do not ask whether you may look. Triage this alert under the standing approvals. Report the verified outcome or the specific decision still needed.)";

pub(crate) fn main_note(lines: &[String]) -> String {
    let mut note = format!("{MAIN_LEAD} The person did not write this.\n");
    for line in lines {
        note.push_str("- ");
        note.push_str(line);
        note.push('\n');
    }
    note.push_str(MAIN_NOTE_END);
    note
}

/// The lines of a note `main_note` wrote, or `None` for any other text (also one whose lines it cannot tell apart).
pub(crate) fn main_note_lines(note: &str) -> Option<Vec<String>> {
    let body = note
        .strip_prefix(MAIN_LEAD)?
        .strip_prefix(" The person did not write this.\n")?
        .strip_suffix(MAIN_NOTE_END)?;
    body.split_terminator('\n')
        .map(|line| line.strip_prefix("- ").map(str::to_owned))
        .collect()
}

/// Whether a reply is the quiet answer and not one word more. A reply that adds why there is nothing to tell is
/// quiet too (`is_quiet`), but it says something, so the chat keeps it.
pub(crate) fn says_only_quiet(reply: &str) -> bool {
    // Most replies are longer than the answer with any marks around it, and are not looked at.
    reply.len() <= 80 && is_quiet(reply) && plain(reply) == QUIET.to_lowercase()
}

/// Whether a reply to a recurring check-in says that there is nothing to tell.
pub(crate) fn is_quiet(reply: &str) -> bool {
    let plain = plain(reply);
    let quiet = QUIET.to_lowercase();
    plain == quiet || (plain.starts_with(&quiet) && reply.chars().count() <= 80)
}

/// The words of a reply in lower case, without marks.
fn plain(reply: &str) -> String {
    reply
        .chars()
        .filter(|c| c.is_alphanumeric() || c.is_whitespace())
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bots::testing;

    #[test]
    fn todo_context_prioritizes_review_and_ready_work_over_blocked_queue() {
        use super::super::todos::{PlanItem, TodoPatch, create_plan, patch};
        use serde_json::json;
        let (_dir, history) = testing::journal(&["Infra"]);
        let db = history.db().unwrap();
        let mut items = vec![
            json!({"key":"scene","title":"Scene 2"}),
            json!({"key":"voice","title":"Voice","parent":"scene"}),
        ];
        for i in 0..8 {
            items.push(json!({"title":format!("Blocked stage {i}"),"depends_on":["voice"]}));
        }
        items.extend([
            json!({"key":"ready","title":"Independent stills","parent":"scene"}),
            json!({"key":"failed","title":"Failed export"}),
            json!({"key":"active","title":"Active export","status":"in_progress"}),
        ]);
        let items: Vec<PlanItem> = serde_json::from_value(json!(items)).unwrap();
        let created = create_plan(&db, "infra-id", items, "bot", 1000)
            .unwrap()
            .unwrap();
        for (key, status, detail) in [
            ("voice", "in_review", "Approve the read"),
            ("failed", "failed", "Encoding failed"),
        ] {
            patch(
                &db,
                "infra-id",
                created.keys[key],
                TodoPatch {
                    status: Some(status.into()),
                    detail: Some(detail.into()),
                    ..Default::default()
                },
                2000,
            )
            .unwrap()
            .unwrap()
            .unwrap();
        }
        let text = todo_context(&db, "infra-id").unwrap();
        let failed = text.find("[failed] Failed export").unwrap();
        let review = text
            .find("[in_review] Voice (in Scene 2) — Approve the read")
            .unwrap();
        let active = text.find("[in_progress] Active export").unwrap();
        let ready = text
            .find("[queued] Independent stills (in Scene 2)")
            .unwrap();
        assert!(failed < review && review < active && active < ready);
        assert!(text.contains("8 blocked queued tasks") && !text.contains("Blocked stage"));
        assert!(text.len() < 1800);
    }

    #[test]
    fn todo_notes_show_only_current_bots_open_tracked_work_and_bound_the_context() {
        let (_dir, history) = super::super::testing::journal(&["Infra", "Other"]);
        let db = history.db().unwrap();
        let create = |bot, text, state, source| {
            super::super::todos::create(&db, bot, text, state, source, None, 1000)
                .unwrap().unwrap()
        };
        let active = create("infra-id", "Finish OAuth setup", "in_progress", "bot");
        create("other-id", "Other bot task", "queued", "user");
        let done = create("infra-id", "Already completed", "queued", "user");
        super::super::todos::transition(&db, "infra-id", done.id, "done", None, None, 1001)
            .unwrap().unwrap().unwrap();
        create("infra-id", "Old helper task", "in_progress", "helper");
        super::super::todos::upsert_external(
            &db,
            "infra-id",
            serde_json::from_value(serde_json::json!({
                "items": [{"external_ref": "deastro:1", "title": "Passive mirrored item", "status": "in_progress"}]
            })).unwrap(),
            1002,
        )
        .unwrap()
        .unwrap();
        let long_title = "🚀".repeat(90);
        for _ in 0..8 {
            create("infra-id", &long_title, "queued", "user");
        }
        let text = todo_context(&db, "infra-id").unwrap();
        assert!(text.contains(&format!("#todo-{} [in_progress] Finish OAuth setup", active.id)));
        assert!(text.contains("More open tasks"));
        assert!(!text.contains("Other bot task"));
        assert!(!text.contains("Already completed"));
        assert!(!text.contains("Old helper task"));
        assert!(!text.contains("Passive mirrored item"));
        assert!(text.len() < 1200);
        let memory = super::super::memory::compact_for_launch(&db, "infra-id").unwrap().unwrap();
        assert!(memory.contains(&text));
    }

    #[test]
    fn requests_of_the_person_stand_above_any_backlog_and_none_is_left_out() {
        const NOW: i64 = 1_900_000_000_000;
        const HOUR: i64 = 60 * 60 * 1_000;
        let (_dir, history) = testing::journal(&["Infra"]);
        let key = testing::session(&history, "Infra", "t1");
        let agent = testing::bot(&history, "Infra").agent_name;
        let (sent, unseen) = {
            let db = history.db().unwrap();
            // Older work the bot touched later: before, it filled all six places.
            for i in 0..12 {
                super::super::todos::create(&db, "infra-id", &format!("Old backlog {i}"), "in_progress", "bot", None, NOW - HOUR + i)
                    .unwrap()
                    .unwrap();
            }
            let ask = |text: &str, state: &str| -> (i64, i64) {
                let task: i64 = db
                    .query_row(
                        "INSERT INTO journal(core_id, address, created_ms, agent, kind, state, text, detail, at_ms)
                         SELECT core_id, address, created_ms, ?2, 'task', ?3, ?4, 'steer', ?5
                         FROM journal WHERE launch_key = ?1 RETURNING id",
                        rusqlite::params![key, agent, state, text, NOW - 72 * HOUR],
                        |r| r.get(0),
                    )
                    .unwrap();
                let (todo, created) =
                    super::super::todo_autotrack::track_person_task(&db, "infra-id", task, text, NOW - 72 * HOUR)
                        .unwrap()
                        .unwrap();
                assert!(created);
                (task, todo)
            };
            let sent = ask("Fix the login button in the Mac app", "sent");
            let unseen = ask("Send the invoice report to the accountant", "start_not_observed");

            let text = todo_context_at(&db, "infra-id", &[], NOW).unwrap();
            let at = |todo: i64| text.find(&format!("\n- #todo-{todo} [in_progress]")).expect(&text);
            let backlog = text.find("Old backlog").unwrap();
            assert!(at(sent.1) < backlog && at(unseen.1) < backlog, "{text}");
            let line = |todo: i64| text[at(todo)..].trim_start().lines().next().unwrap().to_owned();
            assert!(line(sent.1).contains("[not answered] [untouched 3d]"), "{text}");
            assert!(line(unseen.1).contains("[not answered, delivery not confirmed]"), "{text}");
            assert!(text.contains("More open tasks"), "{text}");
            (sent, unseen)
        };

        // A later turn of the very session the messages were typed into names them too.
        let turn = crate::bots::with_live_todos(&history, &agent, "Another turn.".to_owned());
        for (_, todo) in [sent, unseen] {
            assert!(turn.contains(&format!("#todo-{todo} [in_progress]")), "{turn}");
        }

        let db = history.db().unwrap();
        // More requests than fit as whole lines are still all named.
        db.execute(
            "WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM seq WHERE n < 30)
             INSERT INTO bot_todos(bot, title, status, source, created_ms, updated_ms, external_ref)
             SELECT 'infra-id', 'A long request of the person, number ' || n, 'in_progress', 'bot', ?1, ?1,
                    'journal:' || (900000 + n) FROM seq",
            [NOW - HOUR],
        )
        .unwrap();
        let text = todo_context_at(&db, "infra-id", &[], NOW).unwrap();
        let asked: Vec<i64> = db
            .prepare("SELECT id FROM bot_todos WHERE external_ref LIKE 'journal:%'")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(asked.len(), 32);
        let named: Vec<&str> = text.split(|c: char| !(c.is_alphanumeric() || c == '#' || c == '-')).collect();
        for todo in asked {
            assert!(named.contains(&format!("#todo-{todo}").as_str()), "#todo-{todo} is missing: {text}");
        }
        assert!(text.len() <= 1799);

        // Once answered and a day old, it is ordinary open work.
        let reply: i64 = db
            .query_row(
                "INSERT INTO journal(core_id, address, created_ms, agent, kind, state, text, reply_for, at_ms)
                 SELECT core_id, address, created_ms, ?2, 'reply', 'received', 'On it.', ?1, ?3
                 FROM journal WHERE launch_key = ?1 RETURNING id",
                rusqlite::params![key, agent, NOW - 71 * HOUR],
                |r| r.get(0),
            )
            .unwrap();
        db.execute("INSERT INTO journal_reply_links(reply_id, task_id) VALUES (?1, ?2)", [reply, sent.0]).unwrap();
        let requests = super::super::todos::person_requests(&db, "infra-id", NOW).unwrap();
        assert!(!requests.contains_key(&sent.1) && requests.contains_key(&unseen.1));
    }

    #[test]
    fn untouched_in_progress_todos_are_flagged_also_when_they_do_not_fit() {
        const NOW: i64 = 1_900_000_000_000;
        const HOUR: i64 = 60 * 60 * 1_000;
        let (_dir, history) = testing::journal(&["Infra"]);
        let db = history.db().unwrap();
        let create = |title: &str, status: &str, at: i64| {
            super::super::todos::create(&db, "infra-id", title, status, "bot", None, at).unwrap().unwrap().id
        };
        let fresh = create("Fresh work", "in_progress", NOW - HOUR);
        let only_fresh = todo_context_at(&db, "infra-id", &[], NOW).unwrap();
        assert!(!only_fresh.to_lowercase().contains("untouched"), "{only_fresh}");
        create("Old but only planned", "queued", NOW - 90 * HOUR);
        let old: Vec<i64> = (0..9).map(|i| create(&format!("Old work {i}"), "in_progress", NOW - 72 * HOUR - i)).collect();

        let text = todo_context_at(&db, "infra-id", &[], NOW).unwrap();
        assert!(text.contains(&format!("#todo-{fresh} [in_progress] Fresh work\n")), "{text}");
        assert_eq!(text.matches("[untouched 3d]").count(), 5, "{text}");
        let hidden = old[5..].iter().map(|id| format!("#todo-{id}")).collect::<Vec<_>>().join(", ");
        assert!(text.contains(&format!("4 more in_progress untouched for over 24 h: {hidden}\n")), "{text}");
        assert!(text.contains("Untouched ones: check the real state"), "{text}");
    }

    #[test]
    fn full_mode_snapshot_requires_a_decision_before_irreversible_unique_data_loss() {
        use crate::bot_agent_settings::HardBrake;

        let (_scratch, history) = crate::bots::testing::journal(&["Infra"]);
        let bot = crate::bots::testing::bot(&history, "Infra");
        let policy = EffectivePolicy {
            hard_brakes: vec![HardBrake::IrreversibleUniqueDataLoss],
            ..Autonomy::Full.into()
        };
        let expected = [
            "- Mode: Full",
            "- Hard brakes requiring the person's decision: [irreversible_unique_data_loss].",
            "- Execute routine authorized work within Effective Permissions without asking. Wait for the person's decision before acting on any configured hard brake. Tool approval gates still apply. After fixing a blocker, resume the authorized task, verify the result and report back.",
        ];
        for note in [
            standing(&bot, "swarmhub-herdr", true, policy.clone(), &[]),
            autonomy_changed(policy),
        ] {
            let lines: Vec<_> = note.lines().filter(|line| {
                line.contains("Mode:") || line.contains("Hard brakes") ||
                    line.contains("authorized work") || line.contains("irreversible")
            }).collect();
            assert_eq!(lines, expected);
            assert!(note.contains("Reading needs no yes") && note.contains("If a safety check refuses a read, do not go around it"));
        }
    }

    #[test]
    fn checkin_guidance_mentions_jobs_that_notify() {
        let (_scratch, history) = testing::journal(&["Jarvis"]);
        let bot = testing::bot(&history, "Jarvis");
        let note = standing(&bot, "swarmhub-herdr", false, Autonomy::Balanced, &[]);
        assert!(note.contains("Jobs (sb-codejob) and helpers report their end: no check-in for them, except one late backstop (~2x expected time) for a long job."));
        assert!(note.contains("checkin list|cancel ID"));
    }

    #[test]
    fn bots_are_told_to_split_work_into_helpers_in_their_own_worktrees() {
        let (_scratch, history) = testing::journal(&["Jarvis", "Infra"]);
        let all: Vec<Bot> = ["Jarvis", "Infra"].iter().map(|name| testing::bot(&history, name)).collect();
        let mut alone = all[1].clone();
        alone.may_message = false;
        for bot in [&all[1], &alone] {
            let note = standing(bot, "swarmhub-herdr", false, Autonomy::Balanced, &[]);
            for said in [
                FAN_OUT,
                "helper start --difficulty easy|medium|hard --kind KIND \"TASK\"",
                "KIND: `helper kinds`",
                "Keep main turns lean (<20 tool calls)",
                "reply <20s",
                "offload step 1",
                "parallel helpers",
                "--worktree --after \"NEXT STEP\"",
                "end turn",
                "avoid `helper wait` in chat",
                "--worktree for code",
                "no git stash",
                "≤2 release builds/host",
            ] {
                assert!(note.contains(said), "{said}: {note}");
            }
        }
    }

    #[test]
    fn the_main_bot_is_told_to_use_fleet_notes() {
        let (_scratch, history) = testing::journal(&["Jarvis", "Infra"]);
        let all: Vec<Bot> = ["Jarvis", "Infra"].iter().map(|name| testing::bot(&history, name)).collect();
        let line = "For a fact every bot should know (a model to use, a rule, a changed address), set a fleet note (MCP fleet_note_set or \"swarmhub-herdr bot fleet-note set KEY TEXT\") instead of telling each bot.";
        let main = standing(&all[0], "swarmhub-herdr", false, Autonomy::Balanced, &[]);
        assert!(all[0].main && main.contains(line));
        let other = standing(&all[1], "swarmhub-herdr", false, Autonomy::Balanced, &[]);
        assert!(!other.contains("fleet note"));
    }

    #[test]
    fn the_main_bot_offers_a_dedicated_bot_for_a_new_ongoing_topic_without_nagging() {
        let (_scratch, history) = testing::journal(&["Jarvis", "Infra"]);
        let all: Vec<Bot> = ["Jarvis", "Infra"].iter().map(|name| testing::bot(&history, name)).collect();
        assert!(all[0].main && all[0].takes_initiative && !all[1].main);
        for level in [Autonomy::Careful, Autonomy::Balanced, Autonomy::Full] {
            let main = standing(&all[0], "swarmhub-herdr", true, level, &["Claude".into(), "Codex".into()]);
            let offers: Vec<_> = main.lines().filter(|line| line.contains("a dedicated bot for it")).collect();
            assert_eq!(offers, [NEW_BOT_OFFER], "{level:?}");
            for said in [
                // When: a new lasting topic of the person's that no bot has yet, and after the answer itself.
                "When the person brings up a genuinely new, distinct, ongoing topic, project or workflow no bot covers",
                "answer first, then ask whether to create a dedicated bot for it",
                // Why it is worth it.
                "say why it is worth it",
                "clean, isolated context and memory",
                "own workspace, permissions and schedule",
                "parallel background work without cluttering this chat",
                // When not.
                "Never for quick one-off questions",
                "at most once per topic",
                "after a no or no answer, drop it for good",
                // Nothing is created before the yes, and nothing more is asked after it.
                "Only on a yes, create it right away with `bot_create`",
            ] {
                assert!(offers[0].contains(said), "{level:?} {said}");
            }
            // A bot the person asks for is still created at once, or confirmed first where they want that.
            assert!(main.contains("When the person directly asks you to create a bot, create it immediately via MCP `bot_create` or `swarmhub-herdr bot create NAME --instructions TEXT` (no separate approval card), unless your instructions say to confirm first."));
            assert!(crate::core::validate_task(&main).is_ok());
            // Only the main bot can create bots, so no other bot offers one.
            let other = standing(&all[1], "swarmhub-herdr", true, level, &[]);
            assert!(!other.contains("a dedicated bot for it") && !other.contains("bot_create"), "{level:?}");
            // A main bot whose initiative the person turned off offers nothing, but creates what they ask for.
            let quiet = Bot { takes_initiative: false, ..all[0].clone() };
            let quiet = standing(&quiet, "swarmhub-herdr", true, level, &[]);
            assert!(!quiet.contains("a dedicated bot for it") && quiet.contains("`bot_create`"), "{level:?}");
        }
        // It is read at every start and shares one task with the main bot's mission journal.
        assert!(NEW_BOT_OFFER.len() <= 500, "{} bytes", NEW_BOT_OFFER.len());
    }

    #[test]
    fn compact_handoff_template_preserves_scope_and_fits_the_budget() {
        let (_scratch, history) = testing::journal(&["Infra"]);
        let bot = testing::bot(&history, "Infra");
        let prompt = standing(&bot, "swarmhub-herdr", true, Autonomy::Balanced, &[]);
        let template = prompt.lines().find(|line| line.contains(" bot handoff NAME ")).unwrap();
        assert!(template.chars().count() <= 900);
        for required in [
            "<=900 chars", "TASK", "APPROVAL", "verbatim scope", "approver", "ref", "explicit exclusions",
            "TARGET", "CONTEXT REF", "workspace file", "Page path", "never paste raw logs/diffs",
            "DONE WHEN", "Never infer or widen consent",
        ] {
            assert!(template.contains(required), "missing {required}");
        }
    }

    #[test]
    fn the_standing_note_says_how_to_behave_and_only_the_commands_a_bot_may_use() {
        let (_scratch, history) = testing::journal(&["Jarvis", "Infra", "Shop"]);
        let all: Vec<Bot> = ["Jarvis", "Infra", "Shop"]
            .iter()
            .map(|name| testing::bot(&history, name))
            .collect();
        let note = standing(&all[1], "swarmhub-herdr", true, Autonomy::Balanced, &[]);
        let dyn_note = dynamic_context(&all[1], &all, "swarmhub-herdr", Some(&all[0]), "");
        assert!(note.starts_with("[SwarmHub notes for the bot \"Infra\"]"));
        for said in [
            "Do what the person asks of you",
            "Read-only inspection needs no additional consent",
            "resume the authorized task",
            "restore the affected service to its known working configuration",
            "independent, complete, readable copy",
            "it needs no yes from the person",
            "without asking permission for its steps",
            "Removing files that can be made again",
            "deleting data that cannot be made again or restored",
            "sending something out of this server to other people",
            "Ask once, with what you recommend",
            "look into it when looking only reads",
            "swarmhub-herdr bot ask NAME",
            "swarmhub-herdr bot tell NAME",
            "swarmhub-herdr bot handoff NAME",
            "swarmhub-herdr checkin in 30m",
            "swarmhub-herdr bot todo add --active \"TITLE\"",
            "Given a secret or asked to remember one? Run `vault request` or `vault propose` AND `playbook_upsert` now",
            "Chrome/Vault key names only, never values",
            "`playbook_verify` after success",
            "one plain call, literal path. \"Not run\": resend so, once. Blocked: leave it.",
            "Track every task as a Todo. Check `todo_list`.",
            "`todo_add` with `active: true`",
            "in_progress first, then unblocked queued by sort_order and id",
            "`todo_dismiss` obsolete work",
            "`todo_review` only for a check by a named bot, Jarvis or review helper, never the person",
            "`todo_wait` (what for, next check date) if it must wait",
            "`todo_fail` with a reason if blocked",
            "`todo_start` the next ready Todo",
            "until no actionable Todos remain",
            "Daily when idle, audit `todo_list` against verified reality",
            "Verify and close your own work with `todo_done`",
            "swarmhub-herdr bot job submit KEY -",
            "bot completion inbox",
            "swarmhub-herdr bot park file ID -",
        ] {
            assert!(note.contains(said), "{said}");
        }
        assert!(dyn_note.contains("\"Jarvis\", \"Shop\""));
        assert!(
            !dyn_note.contains("\"Infra\","),
            "a bot is not told to write to itself"
        );
        assert!(!note.contains("promise_record") && !note.contains("promise add"));
        assert!(!note.contains("Other bots here now"));
        assert!(!note.contains("You are the main bot"));
        // Allow for compiled permissions and the playbook instructions while bounding the standing note.
        assert!(note.len() < 6_400, "{} bytes", note.len());
        // Bots are never told to add default:/deadline: 45m or expect SwarmHub to auto-answer cards.
        assert!(note.contains("Every `choices` card names `recommended: OPTION`"));
        assert!(note.contains("SwarmHub never clicks or auto-answers a card for the person — wait for their reply."));
        assert!(!note.contains("default:") && !note.contains("deadline: 45m") && !note.contains("SwarmHub sends"));
        assert!(note.contains("When your situation changes (new version, decided elsewhere), withdraw cards that no longer apply"));
        assert!(note.contains("bot card withdraw ID WHY") && note.contains("bot card keep ID"));
        assert!(note.contains("`draft`s") && note.contains("bot card list"));
        assert!(!note.contains("Before deleting anything") && !note.contains("you only offer"));
        // The careful level asks before deleting, sending, spending or deploying; the standing operational
        // approvals are its only exceptions.
        let careful = standing(&all[1], "swarmhub-herdr", true, Autonomy::Careful, &[]);
        for said in [
            "you only offer",
            "wait for the person's yes",
            "Before deleting anything, sending something out of this server",
            "unless the standing operational approvals below cover it",
            "Read-only inspection needs no additional consent",
        ] {
            assert!(careful.contains(said), "{said}");
        }
        // Every level that still asks stops asking about what the person said not to ask about.
        for asks in [&note, &careful] {
            assert!(asks.contains("tells you not to ask about a kind of action"));
        }
        assert!(crate::core::validate_task(&note).is_ok());
        let main = standing(&all[0], "swarmhub-herdr", false, Autonomy::Balanced, &["Claude".into()]);
        assert!(main.contains("You are the main bot") && main.contains("never ask whether you may look") && main.contains("coordinate one owner"));
        assert!(main.contains("Proactively look for ways to improve how work gets done"));
        assert!(!main.contains("Multiple AIs are connected here"));
        let main_multi = standing(
            &all[0],
            "swarmhub-herdr",
            false,
            Autonomy::Balanced,
            &["Claude".into(), "Codex".into()],
        );
        assert!(
            main_multi.contains("Multiple AIs are connected here (Claude, Codex)")
                && main_multi.contains("turned cross-AI review on")
        );
        assert!(crate::core::validate_task(&main_multi).is_ok());
        let non_main_multi = standing(
            &all[1],
            "swarmhub-herdr",
            false,
            Autonomy::Balanced,
            &["Claude".into(), "Codex".into()],
        );
        assert!(!non_main_multi.contains("Multiple AIs are connected here") && !non_main_multi.contains("Proactively look for ways to improve"));
        // The switches take the commands away, not only the permission.
        let silent = Bot {
            may_message: false,
            takes_initiative: false,
            ..all[0].clone()
        };
        let note = standing(&silent, "swarmhub-herdr", false, Autonomy::Careful, &["Claude".into(), "Codex".into()]);
        assert!(note.contains("do not write to other bots, ask the person instead"));
        assert!(!note.contains("bot ask") && !note.contains("checkin in"));
        assert!(!note.contains("You are the main bot") && !note.contains("Multiple AIs are connected here"));
        // A bot that takes no messages is not offered to the others.
        let closed = Bot {
            takes_messages: false,
            ..all[2].clone()
        };
        let dyn_closed = dynamic_context(&all[1], &[all[0].clone(), all[1].clone(), closed], "x", None, "");
        assert!(dyn_closed.contains("\"Jarvis\"") && !dyn_closed.contains("\"Shop\""));
    }

    #[test]
    fn tell_text_says_no_reply_needed() {
        let told = tell("Infra", 7, "The build server moved.");
        assert!(told.contains("The build server moved."));
        assert!(told.ends_with("No reply needed."), "{told}");
        let (_scratch, history) = testing::journal(&["Manager", "Writer"]);
        let all = super::super::all(&history.db().unwrap()).unwrap();
        let note = standing(&all[1], "swarmhub-herdr", false, Autonomy::Balanced, &[]);
        assert!(note.contains("Never answer a tell, not even with \"noted\"."), "{note}");
        assert!(!autonomy_changed(Autonomy::Full).contains("Answer with one short sentence"));
    }

    #[test]
    fn main_knows_sleeping_peers_and_sleep_effects() {
        let (_scratch, history) = testing::journal(&["Manager", "Writer", "Research"]);
        let mut all = super::super::all(&history.db().unwrap()).unwrap();
        all.iter_mut().find(|peer| peer.name == "Research").unwrap().sleeping = true;
        for bot in all.iter().filter(|bot| !bot.sleeping) {
            let note = standing(bot, "swarmhub-herdr", true, Autonomy::Balanced, &[]);
            let dyn_note = dynamic_context(bot, &all, "swarmhub-herdr", Some(&all[0]), "");
            assert!(!dyn_note.lines().find(|s| s.contains("Other bots here now")).unwrap().contains("Research"));
            assert_eq!(dyn_note.contains("Sleeping bots right now: \"Research\""), bot.main);
            assert!(!note.contains("Sleeping bots right now"));
            assert_eq!(note.contains("Offer to sleep or wake"), bot.main);
            assert_eq!(note.contains("Direct person chats still work"), bot.main);
            assert!(crate::core::validate_task(&note).is_ok());
            assert!(crate::core::validate_task(&dyn_note).is_ok());
        }
    }

    #[test]
    fn every_message_says_who_sent_it_and_how_to_answer() {
        let set = Settings::default();
        let asked = ask("sh", "Jarvis", 12, "Which port?", &set);
        assert!(asked.starts_with(
            "[Message from the bot Jarvis, passed on by SwarmHub] ask #12\nWhich port?\n"
        ));
        assert!(asked.contains("sh bot reply 12") && asked.contains("sh bot decline 12"));
        assert!(asked.contains("lapses 10 minutes from now"));
        let told = tell("Jarvis", 13, "Standup moved.");
        assert!(told.contains("tell #13") && told.contains("do not write back"));
        let handed = handoff("sh", "Jarvis", 14, "Ship it.", &set, true);
        assert!(
            handed.contains("hand-off #14")
                && handed.contains("Within 5 minutes run: sh bot accept 14")
        );
        assert!(handed.contains("sh bot reply 14") && handed.contains("started with the person"));
        assert!(
            !handoff("sh", "Jarvis", 14, "Ship it.", &set, false)
                .contains("started with the person")
        );
        assert!(answer("Infra", 12, "5432").starts_with(
            "[Answer from the bot Infra, passed on by SwarmHub] to your ask #12\n5432\n"
        ));
        assert!(answer("Jarvis", 12, "Holding for approval.").contains("do not add a duplicate `choices` card here"));
        assert!(asked.contains("only one bot asks them"));
        assert!(report("Infra", 14, "Done.", true).contains("tell them the result"));
        assert!(declined("Infra", 14, "hand-off", "Not mine.").contains("Bring it to the person"));
        assert!(expired("Infra", 12, "ask", 600, None).contains("within 10 minutes"));
        assert!(expired("Infra", 14, "hand-off", 300, None).contains("The work is still yours"));
        assert!(
            expired(
                "Infra",
                12,
                "ask",
                600,
                Some("its agent could not be started.")
            )
            .contains("did not reach Infra")
        );
        assert!(
            stopped("Infra", 12, "ask", "was stopped by the person")
                .contains("Do not write to Infra about this again")
        );
        let alert = main_note(&["A helper stopped.".into()]);
        assert!(alert.contains("Do not ask whether you may look.") && alert.contains("Triage this alert under the standing approvals"));
        let reminded = reminder("sh", "Jarvis", 12, "ask", Some(545));
        assert!(
            reminded.contains("the ask #12 from Jarvis is still open")
                && reminded.contains("sh bot reply 12")
        );
        assert!(
            reminded.contains("It lapses 9 minutes from now.")
                && crate::core::validate_task(&reminded).is_ok()
        );
        assert!(
            reminder("sh", "Jarvis", 14, "hand-off", None)
                .contains("Run: sh bot accept 14, or: sh bot decline 14")
        );
        for text in [asked, told, handed] {
            assert!(crate::core::validate_task(&text).is_ok());
        }
        assert_eq!(
            [
                span(600),
                span(300),
                span(90),
                span(60),
                span(3_600),
                span(7_200),
                span(1)
            ],
            [
                "10 minutes",
                "5 minutes",
                "90 seconds",
                "1 minute",
                "1 hour",
                "2 hours",
                "1 second"
            ]
        );
    }

    #[test]
    fn only_a_reply_that_says_nothing_else_is_quiet() {
        for quiet in [
            "NOTHING TO REPORT",
            "nothing to report.",
            "**Nothing to report**",
            " `NOTHING TO REPORT` \n",
            "Nothing to report: the flag file is not there yet.",
        ] {
            assert!(is_quiet(quiet), "{quiet}");
        }
        for loud in [
            "",
            "The deploy failed.",
            "There is nothing to report except that the disk is full.",
            "Nothing to report on the build, but the deploy failed twice and somebody should look at the logs soon.",
        ] {
            assert!(!is_quiet(loud), "{loud}");
            assert!(!says_only_quiet(loud), "{loud}");
        }
        for only in ["NOTHING TO REPORT", "nothing to report.", "**Nothing to report**", " `NOTHING TO REPORT` \n"] {
            assert!(says_only_quiet(only), "{only}");
        }
        for more in [
            "Nothing to report: the flag file is not there yet.",
            "NOTHING TO REPORT\n\nThe deploy failed.",
            "Nothing to report 2",
        ] {
            assert!(!says_only_quiet(more), "{more}");
        }
    }

    #[test]
    fn every_checkin_re_raises_an_unanswered_blocking_card() {
        let once = checkin("swarmhub-herdr", 7, "Check the release.", None, 0, chrono_tz::UTC);
        let often = checkin("swarmhub-herdr", 8, "Look at CI.", Some("every 2 hours"), 0, chrono_tz::UTC);
        for text in [&once, &often] {
            assert!(text.contains("Still waiting: QUESTION"), "{text}");
            assert!(text.contains("not a new card"), "{text}");
            assert!(text.contains("If it was yours to decide, withdraw the card and decide instead."), "{text}");
            assert!(!text.contains("default:") && !text.contains("SwarmHub sends"), "{text}");
        }
        // A quiet recurring check-in may not hide a card that still waits.
        assert!(often.contains("A card still waiting is never nothing new"));
    }

    #[test]
    fn guidance_compiled_permissions_and_prefix_stability() {
        let (_scratch, history) = testing::journal(&["Jarvis"]);
        let bot = testing::bot(&history, "Jarvis");
        for level in [Autonomy::Careful, Autonomy::Balanced, Autonomy::Full] {
            let policy = EffectivePolicy {
                internal_spend_cap_usd: 1.0,
                internal_spend_scope: vec!["runstage_prod:usr_runstage_dogfood".into()],
                deploy_targets: vec!["ovh".into()],
                ephemeral_internal_tokens: true,
                ..level.into()
            };
            let render = || standing(&bot, "swarmhub-herdr", true, policy.clone(), &[]);
            let prompt = render();
            assert_eq!(prompt, render());
            assert_eq!(prompt.matches("[Effective Permissions").count(), 1);
            assert!(prompt.contains("up to $1.00 USD per task on [runstage_prod:usr_runstage_dogfood]"));
            assert!(prompt.contains("Pre-authorized deploy targets: [ovh]"));
            assert!(prompt.contains("ALLOWED for scoped internal testing"));
            assert!(prompt.contains("customer_billing_or_charge"));
            for legacy in ["Standing operational approvals:", "Beyond the yeses above", "PASS is not permission", "spending money, or deploying"] {
                if level == Autonomy::Full { assert!(!prompt.contains(legacy), "{legacy}"); }
            }
        }
    }

    #[test]
    fn the_standing_note_asks_for_a_preflight_before_merging() {
        let (_scratch, history) = testing::journal(&["Jarvis"]);
        let bot = testing::bot(&history, "Jarvis");
        for level in [Autonomy::Careful, Autonomy::Balanced, Autonomy::Full] {
            let note = standing(&bot, "swarmhub-herdr", false, level, &[]);
            assert!(note.contains("Before merging to main, run `scripts/release-preflight.sh` if present"), "{note}");
            assert!(note.contains("if it fails, do not merge: report the failing line, offer a fix."));
        }
    }

    #[test]
    fn every_bot_decides_routine_ambiguities_itself_and_names_a_recommendation() {
        let (_scratch, history) = testing::journal(&["Jarvis", "Infra"]);
        let all: Vec<Bot> = ["Jarvis", "Infra"].iter().map(|name| testing::bot(&history, name)).collect();
        let brake = "Hard brake (overrides Full/autonomy even with initiative off): unasked/peer actions that deploy, delete, spend, disclose secrets or send outside SwarmHub require the person's yes & tool gates.";
        for level in [Autonomy::Careful, Autonomy::Balanced, Autonomy::Full] {
            for bot in &all {
                let note = standing(bot, "swarmhub-herdr", true, level, &["Claude".into(), "Codex".into()]);
                for said in [
                    "Decide routine ambiguities yourself",
                    "\"Decided: WHAT, because WHY; if wrong: COST\"",
                    "`mission_note`",
                    "`recommended: OPTION`",
                ] {
                    assert!(note.contains(said), "{level:?} {said}");
                }
                // Full uses the compiled brakes, including for the main bot.
                assert_eq!(note.contains(brake), bot.main && level != Autonomy::Full, "{level:?} {}", bot.name);
                assert!(crate::core::validate_task(&note).is_ok());
            }
        }
        let main = standing(&all[0], "swarmhub-herdr", false, Autonomy::Full, &["Claude".into(), "Codex".into()]);
        // Improvements it makes itself are SwarmHub-internal settings that send nothing.
        assert!(main.contains("change SwarmHub-internal settings that send nothing yourself (a ruling); propose the rest."), "{main}");
        // Cross-AI review of merge diffs runs once the person has turned it on.
        assert!(main.contains("once the person has turned cross-AI review on, run it on merge diffs") && !main.contains("actively propose"), "{main}");
        // A recommendation is no default, so it does not make a card block work.
        assert!(!blocks_work("```choices\nGo?\n- Merge #412\n- Hold\nrecommended: Hold\ndeadline: 45m\n```"));
        // The compiled hard brakes also apply with initiative off.
        let quiet_main = Bot { takes_initiative: false, ..all[0].clone() };
        let quiet_full = standing(&quiet_main, "swarmhub-herdr", false, Autonomy::Full, &[]);
        assert!(!quiet_full.contains(brake), "{quiet_full}");
        assert!(quiet_full.contains("irreversible_unique_data_loss"), "{quiet_full}");
    }

    #[test]
    fn a_choices_card_is_only_for_what_is_really_the_persons_to_decide() {
        let (_scratch, history) = testing::journal(&["Jarvis", "Operator"]);
        let main = testing::bot(&history, "Jarvis");
        let worker = testing::bot(&history, "Operator");
        let silent = Bot { may_message: false, ..worker.clone() };
        for level in [Autonomy::Careful, Autonomy::Balanced, Autonomy::Full] {
            for (bot, asks) in [(&main, false), (&worker, true), (&silent, false)] {
                let note = standing(bot, "swarmhub-herdr", true, level, &[]);
                let rule: Vec<_> = note.lines().filter(|line| line.starts_with("- `choices` cards are only for")).collect();
                assert_eq!(rule.len(), 1, "{level:?} {}: {note}", bot.name);
                for said in [
                    // What stays with the person: the level's own brakes, and what no level names.
                    "what these rules leave to the person",
                    "account linking",
                    "binding contracts, legal, tax",
                    "a true product/business preference",
                    // What never becomes a card.
                    "Never for tactics (a routine web popup, read-only test order, which step first): decide",
                ] {
                    assert!(rule[0].contains(said), "{level:?} {said}");
                }
                assert_eq!(rule[0].contains("`bot ask` the bot that gave you the work, else the main bot."), asks, "{level:?}");
                assert_eq!(rule[0].ends_with("decide yourself."), !asks, "{level:?}");
                // The brakes themselves are still there.
                assert!(note.contains("- Hard brakes requiring the person's decision: [external_outbound_send, customer_billing_or_charge, prod_secret_mutation, irreversible_unique_data_loss]."), "{level:?}");
            }
            // A change of level replaces the earlier notes about asking, so it says this again.
            assert!(autonomy_changed(level).contains(CARDS), "{level:?}");
        }
    }

    #[test]
    fn the_standing_note_asks_for_a_review_but_keeps_the_merge_under_the_autonomy_rules() {
        let (_scratch, history) = testing::journal(&["Jarvis"]);
        let bot = testing::bot(&history, "Jarvis");
        for level in [Autonomy::Careful, Autonomy::Balanced, Autonomy::Full] {
            let note = standing(&bot, "swarmhub-herdr", false, level, &[]);
            assert!(note.contains("helper start --review") && note.contains("fix FAIL/CONCERNS"), "{note}");
            assert!(
                note.contains("max 1/PR")
                    && note.contains("re-review only FAIL"),
                "{note}"
            );
            assert_eq!(note.contains("PASS is not permission to merge"), level != Autonomy::Full);
            // Only a verdict read through the CLI, which checks the checkout, is trusted.
            assert!(note.contains("trust only a verdict read with `helper read NAME`"), "{note}");
            let line = note.lines().find(|line| line.contains("helper start --review")).unwrap().to_lowercase();
            for never in ["do not ask", "don't ask", "no need to ask", "without asking", "no yes", "needs no", "just merge"] {
                assert!(!line.contains(never), "{never}: {line}");
            }
            assert!(crate::core::validate_task(&note).is_ok());
        }
    }

    #[test]
    fn work_a_swarmhub_note_asks_for_is_unasked_work_at_every_level_that_asks() {
        for level in [Autonomy::Careful, Autonomy::Balanced] {
            assert!(
                asking(level).contains("Work nobody asked you for (something you noticed, something a note from SwarmHub tells you)"),
                "{level:?}"
            );
        }
        let (_scratch, history) = testing::journal(&["Jarvis", "Infra"]);
        let all = [testing::bot(&history, "Jarvis"), testing::bot(&history, "Infra")];
        let note = standing(&all[1], "swarmhub-herdr", true, Autonomy::Balanced, &[]);
        assert!(note.contains("Escalate at the limit."));
    }

    #[test]
    fn a_card_with_a_default_and_a_deadline_blocks_work() {
        let card = "The release waits on the image.\n\n```choices\nPush the image or revert?\n- Push it (needs your OK)\n- Revert #382\ndefault: Revert #382\ndeadline: 45m\n```";
        assert!(blocks_work(card));
        assert!(!blocks_work("```choices\nWhich?\n- A\n- B\n```"));
        assert!(!blocks_work("```choices\nWhich?\n- A\n- B\ndefault: A\n```"));
        // The lines count only inside a choices fence.
        assert!(!blocks_work("default: A\ndeadline: 5m\n```text\nx\n```"));
        assert!(!blocks_work("```text\ndefault: A\ndeadline: 5m\n```"));
    }

    #[test]
    fn ask_and_handoff_place_closing_command_at_very_end() {
        let set = Settings::default();
        let asked = ask("swarmhub-herdr", "Jarvis", 99, "Check deploy status.", &set);
        let ask_last = asked.lines().last().unwrap();
        assert!(
            ask_last.contains("swarmhub-herdr bot reply 99 \"YOUR ANSWER\"")
                && ask_last.contains("swarmhub-herdr bot decline 99 \"WHY\""),
            "expected closing command on last line of ask, got: {ask_last}"
        );

        let handed = handoff("swarmhub-herdr", "Jarvis", 101, "Take over release.", &set, true);
        let handoff_last = handed.lines().last().unwrap();
        assert!(
            handoff_last.contains("swarmhub-herdr bot accept 101")
                && handoff_last.contains("swarmhub-herdr bot reply 101 \"RESULT\""),
            "expected closing command on last line of handoff, got: {handoff_last}"
        );

        let resumed_open = given_back("swarmhub-herdr", "Jarvis", 102, "Finish fix.", false, &set);
        let resumed_last = resumed_open.lines().last().unwrap();
        assert!(
            resumed_last.contains("swarmhub-herdr bot accept 102")
                && resumed_last.contains("swarmhub-herdr bot reply 102 \"RESULT\""),
            "expected closing command on last line of given_back, got: {resumed_last}"
        );

        let remind = reminder("swarmhub-herdr", "Jarvis", 99, "ask", Some(300));
        let remind_last = remind.lines().last().unwrap();
        assert!(
            remind_last.contains("swarmhub-herdr bot reply 99 \"YOUR ANSWER\""),
            "expected closing command on last line of reminder, got: {remind_last}"
        );
    }

    #[test]
    fn standing_note_is_invariant_under_peer_sleep_wake_and_browser_holder_churn() {
        let (_scratch, history) = testing::journal(&["Jarvis", "Shop", "Infra"]);
        let data = history.file().parent().unwrap();
        let jarvis = testing::bot(&history, "Jarvis");
        let shop = testing::bot(&history, "Shop");
        let infra = testing::bot(&history, "Infra");

        let snap = || -> (String, String) {
            let db = history.db().unwrap();
            let bot = super::super::one(&db, &jarvis.id).unwrap().unwrap();
            let all = super::super::all(&db).unwrap();
            let holder = crate::browser_box::holder(&db, data).unwrap();
            let mission = super::super::missions::standing(&db, &bot).unwrap();
            let static_note = standing(&bot, "swarmhub-herdr", false, Autonomy::Balanced, &[]);
            let dyn_note = dynamic_context(&bot, &all, "swarmhub-herdr", holder.as_ref(), &mission);
            (static_note, dyn_note)
        };

        // Baseline: all peers awake, Jarvis holds Browser Box.
        let (static_0, dyn_0) = snap();
        assert!(dyn_0.starts_with(DYNAMIC_LEAD));
        assert!(dyn_0.contains("Other bots here now: \"Infra\", \"Shop\"") || dyn_0.contains("Other bots here now: \"Shop\", \"Infra\""));
        assert!(!dyn_0.contains("Sleeping bots right now"));
        assert!(dyn_0.contains("You have a browser: the swarmhub_browser tools"));
        assert!(dyn_0.contains("You have no standing mission"));
        assert!(!static_0.contains("Other bots here now") && !static_0.contains("Sleeping bots right now") && !static_0.contains("swarmhub_browser") && !static_0.contains("standing mission"));

        // Churn 1: Infra goes to sleep.
        testing::set_sleeping(&history.db().unwrap(), &infra, true, 100).unwrap();
        let (static_1, dyn_1) = snap();
        assert_eq!(static_1, static_0, "peer sleep must not perturb static standing note");
        assert!(dyn_1.contains("Other bots here now: \"Shop\""));
        assert!(dyn_1.contains("Sleeping bots right now: \"Infra\"."));

        // Churn 2: Browser Box moves from Jarvis to Shop.
        super::super::write(&history, |ctx| super::super::browser::give_to(ctx, Some(&shop))).unwrap().unwrap();
        let (static_2, dyn_2) = snap();
        assert_eq!(static_2, static_0, "browser_box::holder change must not perturb static standing note");
        assert!(dyn_2.contains("Use native read-only tools for public website reads when available. Shop holds the Browser Box"));
        assert!(!dyn_2.contains("You have a browser: the swarmhub_browser tools"));

        // Churn 3: Infra wakes up and Browser Box returns to Jarvis.
        testing::set_sleeping(&history.db().unwrap(), &infra, false, 200).unwrap();
        super::super::write(&history, |ctx| super::super::browser::give_to(ctx, Some(&jarvis))).unwrap().unwrap();
        let (static_3, dyn_3) = snap();
        assert_eq!(static_3, static_0, "peer wake + holder restore must leave static standing note byte-identical");
        assert_eq!(dyn_3, dyn_0, "restored volatile state matches baseline dynamic context");
    }

    #[test]
    fn append_dynamic_moves_handoff_closing_command_once_to_end() {
        let set = Settings::default();
        let handed = handoff("swarmhub-herdr", "Jarvis", 101, "Take over release.", &set, true);
        let dynamic = format!("{DYNAMIC_LEAD}\n- Other bots here now: \"Infra\".");
        let combined = append_dynamic(&handed, &dynamic);
        let closing = handed.lines().last().unwrap();
        assert!(closing.starts_with("Before finishing your turn, "));
        assert_eq!(combined.lines().last(), Some(closing));
        assert_eq!(
            combined.matches("Before finishing your turn, ").count(),
            1,
            "closing command must not be duplicated:\n{combined}"
        );
        let dyn_pos = combined.find(&dynamic).expect("dynamic context present");
        let closing_pos = combined.find(closing).expect("closing command present");
        assert!(dyn_pos < closing_pos, "dynamic context must precede closing command");
        assert!(combined.starts_with("FIRST run: swarmhub-herdr bot accept 101\n"));
        assert_eq!(append_dynamic(&handed, ""), handed);
    }

    #[test]
    fn standing_notes_include_compact_saved_playbooks_index_and_skip_disabled() {
        use super::super::playbooks::{Command, Draft, enabled_summaries, command as pb_cmd};
        let (_scratch, history) = testing::journal(&["Jarvis", "Operator", "Other"]);
        let main = testing::bot(&history, "Jarvis");
        let operator = testing::bot(&history, "Operator");
        let other = testing::bot(&history, "Other");
        let body = "## Canonical State\nVault\n## Preflight (run before delegating or reporting a block)\n1. Check vault\n## Steps\n1. Run flow\n## Known Error Recovery\nRetry";
        let make_draft = |slug: &str, title: &str, priority: i64, always: bool| -> Draft {
            serde_json::from_value(serde_json::json!({
                "slug": slug,
                "title": title,
                "priority": priority,
                "triggers": { "always": always },
                "body_md": body,
            }))
            .unwrap()
        };

        // No playbooks yet -> empty index and standing_with_playbooks matches standing.
        let db = history.db().unwrap();
        assert!(playbook_context(&db, &operator.id).unwrap().is_empty());
        let baseline = standing(&operator, "swarmhub-herdr", true, Autonomy::Balanced, &[]);
        assert_eq!(
            standing_with_playbooks(&operator, "swarmhub-herdr", true, Autonomy::Balanced, &[], &[]),
            baseline
        );
        drop(db);

        super::super::write(&history, |ctx| {
            // Fleet always playbook + fleet playbook shadowed by disabled bot copy + bot-only enabled + bot-only disabled + another bot's playbook.
            pb_cmd(ctx, Some(&main), "*", Command::Upsert(make_draft("bank-login", "Bank login routing", 60, true)))?.unwrap();
            pb_cmd(ctx, Some(&main), "*", Command::Upsert(make_draft("fleet-shadowed", "Shadowed fleet flow", 90, false)))?.unwrap();
            pb_cmd(ctx, Some(&operator), &operator.id, Command::Upsert(make_draft("fleet-shadowed", "Shadowed fleet flow", 90, false)))?.unwrap();
            pb_cmd(ctx, Some(&operator), &operator.id, Command::Disable("fleet-shadowed".into()))?.unwrap();
            pb_cmd(ctx, Some(&operator), &operator.id, Command::Upsert(make_draft("profil-zaufany", "Profil Zaufany signing", 80, false)))?.unwrap();
            pb_cmd(ctx, Some(&operator), &operator.id, Command::Upsert(make_draft("disabled-own", "Disabled local flow", 95, true)))?.unwrap();
            pb_cmd(ctx, Some(&operator), &operator.id, Command::Disable("disabled-own".into()))?.unwrap();
            pb_cmd(ctx, Some(&other), &other.id, Command::Upsert(make_draft("other-only", "Other bot secret flow", 99, true)))?.unwrap();
            Ok(())
        })
        .unwrap();

        let db = history.db().unwrap();
        let summaries = enabled_summaries(&db, &operator.id).unwrap();
        let index = playbook_context(&db, &operator.id).unwrap();
        assert_eq!(index, playbook_index(&summaries));
        assert!(index.len() <= PLAYBOOK_INDEX_MAX_BYTES, "{} bytes", index.len());
        assert!(index.contains("Saved Playbooks"));
        assert!(index.contains("Call playbook_show(slug) before executing matching workflows."));
        assert!(index.contains("- `bank-login`: Bank login routing [always]"), "{index}");
        assert!(index.contains("- `profil-zaufany`: Profil Zaufany signing"), "{index}");
        assert!(!index.contains("fleet-shadowed"), "{index}");
        assert!(!index.contains("disabled-own"), "{index}");
        assert!(!index.contains("other-only"), "{index}");
        // Always-loaded playbook appears ahead of non-always playbook.
        assert!(index.find("bank-login").unwrap() < index.find("profil-zaufany").unwrap());

        let note = standing_with_playbooks(
            &operator,
            "swarmhub-herdr",
            true,
            Autonomy::Balanced,
            &[],
            &summaries,
        );
        assert!(note.contains(&index));
        assert!(note.len() <= 6_400 + PLAYBOOK_INDEX_MAX_BYTES, "{} bytes", note.len());
        assert!(crate::core::validate_task(&note).is_ok());

        // Stress cap: 20 playbooks with long multi-byte titles stay within <=12 items, <=600 bytes, and standing cap <= 7_000.
        let many: Vec<super::super::playbooks::PlaybookSummary> = (0..20)
            .map(|i| super::super::playbooks::PlaybookSummary {
                slug: format!("workflow-{i:02}"),
                title: format!("Standing 🚀 workflow number {i} with extra long description text"),
                always: i == 0,
            })
            .collect();
        let bounded = playbook_index(&many);
        assert!(bounded.len() <= PLAYBOOK_INDEX_MAX_BYTES, "{} bytes: {bounded}", bounded.len());
        let listed_items = bounded.lines().filter(|l| l.starts_with("  - `")).count();
        assert!(listed_items > 0 && listed_items <= PLAYBOOK_INDEX_MAX_ITEMS, "{listed_items}: {bounded}");
        assert!(bounded.contains("more; call playbook_list)"), "{bounded}");
        assert!(bounded.contains("- `workflow-00`:"), "{bounded}");
        assert!(bounded.contains("[always]"), "{bounded}");

        let capped_note = standing_with_playbooks(
            &operator,
            "swarmhub-herdr",
            true,
            Autonomy::Balanced,
            &[],
            &many,
        );
        assert!(capped_note.len() <= 6_400 + PLAYBOOK_INDEX_MAX_BYTES, "{} bytes", capped_note.len());
        assert!(crate::core::validate_task(&capped_note).is_ok());

        // Short titles still cap strictly at PLAYBOOK_INDEX_MAX_ITEMS (12).
        let many_short: Vec<super::super::playbooks::PlaybookSummary> = (0..16)
            .map(|i| super::super::playbooks::PlaybookSummary {
                slug: format!("p{i}"),
                title: format!("T{i}"),
                always: false,
            })
            .collect();
        let short_bounded = playbook_index(&many_short);
        assert_eq!(short_bounded.lines().filter(|l| l.starts_with("  - `")).count(), PLAYBOOK_INDEX_MAX_ITEMS);
        assert!(short_bounded.contains("(+4 more; call playbook_list)"), "{short_bounded}");
        assert!(short_bounded.len() <= PLAYBOOK_INDEX_MAX_BYTES);
    }

    #[test]
    fn playbook_index_secret_mask_expansion_truncates_on_line_boundaries_and_keeps_footer() {
        // Short secret-shaped tokens expand when masked (e.g. 15B -> 28B for Slack, 20B -> 31B for AWS).
        // Constructed via concat! so privacy scanners do not treat fixtures as real credentials.
        let slack_tok = concat!("xo", "xb-", "1234567890");
        let aws_tok = concat!("AK", "IA", "IOSFODNN7EXAMPLE");

        // Build 12 playbooks whose unmasked lines would fit within 600 bytes, while masked expansion
        // exceeds 600 bytes and must drop whole lines cleanly with an intact (+N more) footer.
        let expanding: Vec<super::super::playbooks::PlaybookSummary> = (0..12)
            .map(|i| super::super::playbooks::PlaybookSummary {
                slug: format!("pb-secret-{i:02}"),
                title: if i % 2 == 0 {
                    format!("Use {slack_tok} key")
                } else {
                    format!("Use {aws_tok} key")
                },
                always: i == 0,
            })
            .collect();

        let rendered = playbook_index(&expanding);
        assert!(
            rendered.len() <= PLAYBOOK_INDEX_MAX_BYTES,
            "{} bytes > {PLAYBOOK_INDEX_MAX_BYTES}:\n{rendered}",
            rendered.len()
        );
        assert!(!rendered.contains(slack_tok), "raw slack token leaked:\n{rendered}");
        assert!(!rendered.contains(aws_tok), "raw aws token leaked:\n{rendered}");
        assert!(rendered.contains("[secret hidden:"), "{rendered}");

        let item_lines: Vec<&str> = rendered.lines().filter(|l| l.starts_with("  - `")).collect();
        assert!(
            !item_lines.is_empty() && item_lines.len() < expanding.len(),
            "expected line-boundary truncation, got {} items:\n{rendered}",
            item_lines.len()
        );
        for line in &item_lines {
            assert_eq!(
                line.matches('`').count(),
                2,
                "backticks must stay balanced on every line: {line}"
            );
        }
        let omitted = expanding.len() - item_lines.len();
        let expected_footer = format!("  - (+{omitted} more; call playbook_list)");
        assert_eq!(
            rendered.lines().last(),
            Some(expected_footer.as_str()),
            "footer must remain intact on last line:\n{rendered}"
        );

        // Secret inside a slug that expands also preserves balanced backticks and byte cap
        // (12 unmasked lines fit in <=600B, while masked expansion exceeds 600B).
        let secret_slugs: Vec<super::super::playbooks::PlaybookSummary> = (0..12)
            .map(|i| super::super::playbooks::PlaybookSummary {
                slug: format!("{slack_tok}-{i:02}"),
                title: format!("Flow {i:02} steps"),
                always: false,
            })
            .collect();
        let rendered_slugs = playbook_index(&secret_slugs);
        assert!(rendered_slugs.len() <= PLAYBOOK_INDEX_MAX_BYTES);
        assert!(!rendered_slugs.contains(slack_tok), "{rendered_slugs}");
        let slug_items: Vec<&str> = rendered_slugs.lines().filter(|l| l.starts_with("  - `")).collect();
        assert!(!slug_items.is_empty() && slug_items.len() < secret_slugs.len());
        for line in &slug_items {
            assert_eq!(line.matches('`').count(), 2, "unbalanced backtick: {line}");
        }
        let slug_omitted = secret_slugs.len() - slug_items.len();
        assert_eq!(
            rendered_slugs.lines().last(),
            Some(format!("  - (+{slug_omitted} more; call playbook_list)").as_str()),
            "{rendered_slugs}"
        );
    }

    #[test]
    fn only_main_bot_receives_bot_settings_and_rights_admin_guidance() {
        let (_scratch, history) = crate::bots::testing::journal(&["Jarvis", "Shop"]);
        let jarvis = crate::bots::testing::bot(&history, "Jarvis");
        let shop = crate::bots::testing::bot(&history, "Shop");
        let main_note = standing(&jarvis, "swarmhub-herdr", false, Autonomy::Balanced, &[]);
        let peer_note = standing(&shop, "swarmhub-herdr", false, Autonomy::Balanced, &[]);
        assert!(main_note.contains("bot_settings_show") && main_note.contains("bot_settings_set"));
        assert!(main_note.contains("bot_rights_show") && main_note.contains("bot_rights_set"));
        assert!(!peer_note.contains("bot_settings_set"));
        assert!(!peer_note.contains("bot_rights_set"));
    }

    #[test]
    fn dynamic_context_injects_only_granted_brains_and_isolates_exec_projects() {
        let (_dir, history) = testing::journal(&["Dekreta", "Leon", "Observer"]);
        {
            let db = history.db().unwrap();
            db.execute_batch(
                "INSERT INTO projects(id,name,machine,folder,created_ms,auto_approve_trusted_bots) VALUES
                 (4294967297,'second-brain','local','/second-brain',0,1),
                 (4294967298,'dmt-brain-ops','local','/dmt-ops',0,0),
                 (4294967299,'dmt-brain-exec','local','/dmt-exec',0,1),
                 (4294967300,'reactor-brain-exec','local','/reactor-exec',0,0);
                 UPDATE bots SET projects='[4294967297,4294967298]' WHERE id='dekreta-id';
                 UPDATE bots SET projects='[4294967298,4294967299]' WHERE id='leon-id';
                 UPDATE bots SET projects='[]' WHERE id='observer-id';",
            )
            .unwrap();
        }

        let db = history.db().unwrap();
        let all = super::super::all(&db).unwrap();
        let dekreta = all.iter().find(|b| b.name == "Dekreta").unwrap();
        let leon = all.iter().find(|b| b.name == "Leon").unwrap();
        let observer = all.iter().find(|b| b.name == "Observer").unwrap();

        let dekreta_brains = crate::projects::granted_brains_for_ids(&db, &dekreta.projects).unwrap();
        let dekreta_ctx =
            dynamic_context_with_brains(dekreta, &all, "swarmhub-herdr", None, "", &dekreta_brains);
        assert!(
            dekreta_ctx.contains(
                "- Granted Brains (use `note_context_pack` first): 4294967298 dmt-brain-ops [propose], 4294967297 second-brain [rw]."
            ),
            "unexpected Dekreta context:\n{dekreta_ctx}"
        );
        assert!(!dekreta_ctx.contains("dmt-brain-exec"));
        assert!(!dekreta_ctx.contains("reactor-brain-exec"));

        // Defensive isolation: even if all workspace brains are passed, ungranted *-exec brains are never leaked.
        let all_brains = crate::projects::granted_brains_for_ids(
            &db,
            &[4294967297, 4294967298, 4294967299, 4294967300],
        )
        .unwrap();
        let dekreta_defensive =
            dynamic_context_with_brains(dekreta, &all, "swarmhub-herdr", None, "", &all_brains);
        assert!(!dekreta_defensive.contains("dmt-brain-exec"));
        assert!(!dekreta_defensive.contains("reactor-brain-exec"));

        // Leon (exec-authorized for DMT only) sees dmt-brain-exec + dmt-brain-ops, never reactor-brain-exec.
        let leon_brains = crate::projects::granted_brains_for_ids(&db, &leon.projects).unwrap();
        let leon_ctx =
            dynamic_context_with_brains(leon, &all, "swarmhub-herdr", None, "", &leon_brains);
        assert!(leon_ctx.contains("4294967299 dmt-brain-exec [rw]"), "{leon_ctx}");
        assert!(leon_ctx.contains("4294967298 dmt-brain-ops [propose]"), "{leon_ctx}");
        assert!(!leon_ctx.contains("reactor-brain-exec"));
        assert!(!leon_ctx.contains("second-brain"));

        // Bot with no granted projects omits the Granted Brains line altogether.
        let observer_brains =
            crate::projects::granted_brains_for_ids(&db, &observer.projects).unwrap();
        assert!(observer_brains.is_empty());
        let observer_ctx = dynamic_context_with_brains(
            observer,
            &all,
            "swarmhub-herdr",
            None,
            "",
            &observer_brains,
        );
        assert!(!observer_ctx.contains("Granted Brains"));
    }

    #[test]
    fn standing_note_mentions_message_board_within_size_budget() {
        let (_dir, history) = testing::journal(&["Main", "Worker"]);
        let main = testing::bot(&history, "Main");
        let worker = testing::bot(&history, "Worker");
        for (bot, check_budget) in [(&main, false), (&worker, true)] {
            for fleet in [false, true] {
                let note = standing(bot, "swarmhub-herdr", fleet, Autonomy::Balanced, &[]);
                assert!(note.contains("board_list"), "{note}");
                assert!(note.contains("wait_register"), "{note}");
                let board_lines = note
                    .lines()
                    .filter(|line| line.contains("board_list") || line.contains("Board:"))
                    .count();
                assert!(board_lines <= 2, "expected <=2 lines, got {board_lines}");
                if check_budget {
                    assert!(note.len() < 6_400, "{} bytes (bot={}, fleet={fleet})", note.len(), bot.name);
                }
            }
        }
    }
}
