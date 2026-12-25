//! Compact, always-fresh per-bot memory snapshot (hard-capped at <= 4096 bytes).
//!
//! Fast, read-only SQLite aggregation (zero Core RPCs, zero tool calls) combining:
//! - Active mission & recent mission notes (`bot_missions`, `bot_mission_log`)
//! - Open user and bot tasks (`bot_todos`)
//! - Live & recently finished helpers (`helpers`, `journal`)
//! - Open hand-offs / asks & pending choice/draft cards (`bot_messages`, `bot_cards`)
//! - Recent key facts & `bot_history` / exchange highlights (`bot_history`, `fleet_notes`, `journal`)
//!
//! Exposed via `GET /api/bots/{id}/memory` and injected concisely into both Fast Front Desk
//! prompts and new/rotated heavy-session context so status questions need zero tool calls.

use crate::secret_mask;
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;

/// Hard upper bound (in UTF-8 bytes) for a rendered bot memory snapshot.
pub(crate) const MAX_BYTES: usize = 4096;
/// Compact cap when injected into a cold/rotated heavy CLI session prompt so the
/// standing note + first task still fit comfortably inside `core::MAX_TASK_BYTES`.
pub(crate) const LAUNCH_MAX_BYTES: usize = 2048;

const MISSION_BUDGET: usize = 1200;
const HELPERS_BUDGET: usize = 1000;
const OPEN_ITEMS_BUDGET: usize = 900;
const HIGHLIGHTS_BUDGET: usize = 900;

#[derive(Clone, Debug, Default, Serialize)]
pub(crate) struct MissionSummary {
    pub id: i64,
    pub state: String,
    pub cycle: i64,
    pub objective: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub next_step: String,
    pub notes: Vec<String>,
}

#[derive(Clone, Debug, Default, Serialize)]
pub(crate) struct HelperSummary {
    pub name: String,
    pub difficulty: String,
    pub status: String,
    pub summary: String,
}

#[derive(Clone, Debug, Default, Serialize)]
pub(crate) struct OpenHandoff {
    pub id: i64,
    pub kind: String,
    pub direction: String,
    pub peer: String,
    pub state: String,
    pub summary: String,
}

#[derive(Clone, Debug, Default, Serialize)]
pub(crate) struct PendingCard {
    pub id: i64,
    pub kind: String,
    pub question: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub options: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize)]
pub(crate) struct Sections {
    #[serde(skip_serializing_if = "String::is_empty")]
    pub open_todos: String,
    pub mission: Option<MissionSummary>,
    pub helpers: Vec<HelperSummary>,
    pub handoffs: Vec<OpenHandoff>,
    pub cards: Vec<PendingCard>,
    pub facts: Vec<String>,
    pub history: Vec<String>,
}

impl Sections {
    pub(crate) fn is_empty(&self) -> bool {
        self.open_todos.is_empty()
            && self.mission.is_none()
            && self.helpers.is_empty()
            && self.handoffs.is_empty()
            && self.cards.is_empty()
            && self.facts.is_empty()
            && self.history.is_empty()
    }
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct Snapshot {
    pub bot_id: String,
    pub bot_name: String,
    pub bytes: usize,
    pub max_bytes: usize,
    pub truncated: bool,
    pub text: String,
    pub sections: Sections,
}

/// Builds a compact, read-only, <= 4096-byte memory snapshot for `bot_id`.
/// Returns `Ok(None)` when no registered bot exists with `bot_id`.
pub(crate) fn build(db: &Connection, bot_id: &str) -> rusqlite::Result<Option<Snapshot>> {
    build_with_cap(db, bot_id, MAX_BYTES)
}

/// Builds a compact memory block for injection into new/rotated heavy CLI sessions.
/// Returns `Ok(None)` when the bot does not exist or has no recorded state yet.
pub(crate) fn compact_for_launch(
    db: &Connection,
    bot_id: &str,
) -> rusqlite::Result<Option<String>> {
    compact_for_launch_opts(db, bot_id, true)
}

/// Same as [`compact_for_launch`], omitting `open_todos` when the caller injects the
/// dedicated DB-backed `[Open Todos from DB]` boot list separately.
pub(crate) fn compact_for_launch_without_todos(
    db: &Connection,
    bot_id: &str,
) -> rusqlite::Result<Option<String>> {
    compact_for_launch_opts(db, bot_id, false)
}

fn compact_for_launch_opts(
    db: &Connection,
    bot_id: &str,
    include_open_todos: bool,
) -> rusqlite::Result<Option<String>> {
    let Some(snap) = build_with_cap_opts(db, bot_id, LAUNCH_MAX_BYTES, include_open_todos)? else {
        return Ok(None);
    };
    if snap.sections.is_empty() || snap.text.trim().is_empty() {
        return Ok(None);
    }
    Ok(Some(snap.text))
}

pub(crate) fn build_with_cap(
    db: &Connection,
    bot_id: &str,
    cap: usize,
) -> rusqlite::Result<Option<Snapshot>> {
    build_with_cap_opts(db, bot_id, cap, true)
}

fn build_with_cap_opts(
    db: &Connection,
    bot_id: &str,
    cap: usize,
    include_open_todos: bool,
) -> rusqlite::Result<Option<Snapshot>> {
    let cap = cap.min(MAX_BYTES);
    let canonical = bot_id.to_ascii_lowercase();
    let Some(bot) = super::one(db, &canonical)? else {
        return Ok(None);
    };

    let mission = load_mission(db, &bot.id)?;
    let helpers = load_helpers(db, &bot.id, &bot.agent_name)?;
    let handoffs = load_handoffs(db, &bot.id)?;
    let cards = load_cards(db, &bot.id)?;
    let facts = load_fleet_notes(db)?;
    let history = load_history_highlights(db, &bot.id, &bot.agent_name)?;

    let sections = Sections {
        open_todos: if include_open_todos {
            super::notes::todo_context(db, &bot.id)?
        } else {
            String::new()
        },
        mission,
        helpers,
        handoffs,
        cards,
        facts,
        history,
    };

    let (raw, mut truncated) = render(&bot.name, &sections, cap);
    let masked = secret_mask::mask(&raw);
    let text = if masked.len() > cap {
        truncated = true;
        clip_utf8(&masked, cap)
    } else {
        masked
    };

    Ok(Some(Snapshot {
        bot_id: bot.id,
        bot_name: bot.name,
        bytes: text.len(),
        max_bytes: cap,
        truncated,
        text,
        sections,
    }))
}

fn load_mission(db: &Connection, bot_id: &str) -> rusqlite::Result<Option<MissionSummary>> {
    let row: Option<(i64, String, String, i64, String, String)> = db
        .query_row(
            "SELECT id, state, objective, cycle, next_step, detail
             FROM bot_missions
             WHERE bot = ?1
             ORDER BY CASE state WHEN 'active' THEN 0 WHEN 'paused' THEN 1 ELSE 2 END, id DESC
             LIMIT 1",
            [bot_id],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            },
        )
        .optional()?;

    let Some((id, state, objective, cycle, next_step, detail)) = row else {
        return Ok(None);
    };

    // Prioritize recent mission notes (`note`, `learned`, `did`, `question`, `signal`, `changed`).
    let mut stmt = db.prepare_cached(
        "SELECT kind, cycle, text
         FROM bot_mission_log
         WHERE mission = ?1 AND length(trim(text)) > 0
         ORDER BY CASE WHEN kind = 'note' THEN 0 ELSE 1 END, id DESC
         LIMIT 8",
    )?;
    let mut notes: Vec<String> = stmt
        .query_map([id], |r| {
            let kind: String = r.get(0)?;
            let log_cycle: i64 = r.get(1)?;
            let text: String = r.get(2)?;
            Ok(format!("[{kind} c{log_cycle}] {}", one_line(&text, 160)))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    if !detail.trim().is_empty() && notes.len() < 8 {
        notes.push(format!("[detail] {}", one_line(&detail, 140)));
    }

    Ok(Some(MissionSummary {
        id,
        state,
        cycle,
        objective: one_line(&objective, 220),
        next_step: one_line(&next_step, 160),
        notes,
    }))
}

fn load_helpers(
    db: &Connection,
    bot_id: &str,
    agent_name: &str,
) -> rusqlite::Result<Vec<HelperSummary>> {
    let mut stmt = db.prepare_cached(
        "SELECT h.name, h.difficulty, j.state, j.text, j.detail,
                (SELECT r.text FROM journal r
                 WHERE r.reply_for = j.launch_key AND r.kind = 'reply'
                 ORDER BY r.id DESC LIMIT 1) AS reply_text
         FROM helpers h
         JOIN journal j ON j.id = h.launch
         JOIN journal p ON p.launch_key = h.parent_key
         WHERE p.parent_bot_id = ?1 OR p.agent = ?2
         ORDER BY j.id DESC
         LIMIT 8",
    )?;

    let rows = stmt.query_map(params![bot_id, agent_name], |r| {
        let name: String = r.get(0)?;
        let difficulty: String = r.get(1)?;
        let state: String = r.get(2)?;
        let task: String = r.get(3)?;
        let detail: Option<String> = r.get(4)?;
        let reply: Option<String> = r.get(5)?;

        let (status, summary) = if let Some(reply_text) =
            reply.as_deref().map(str::trim).filter(|s| !s.is_empty())
        {
            ("finished".to_owned(), one_line(reply_text, 140))
        } else if matches!(state.as_str(), "not_sent" | "failed") {
            let reason = detail
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(&task);
            ("failed".to_owned(), one_line(reason, 140))
        } else if state == "pending" {
            ("starting".to_owned(), one_line(&task, 140))
        } else {
            ("running".to_owned(), one_line(&task, 140))
        };

        Ok(HelperSummary {
            name,
            difficulty,
            status,
            summary,
        })
    })?;

    rows.collect()
}

fn load_handoffs(db: &Connection, bot_id: &str) -> rusqlite::Result<Vec<OpenHandoff>> {
    let mut stmt = db.prepare_cached(
        "SELECT m.id, m.kind, m.state, m.sender, m.text,
                coalesce(s.name, m.sender), coalesce(r.name, m.receiver)
         FROM bot_messages m
         LEFT JOIN bots s ON s.id = m.sender
         LEFT JOIN bots r ON r.id = m.receiver
         WHERE (m.sender = ?1 OR m.receiver = ?1)
           AND m.state IN ('open', 'accepted')
           AND m.kind IN ('handoff', 'ask')
         ORDER BY m.id DESC
         LIMIT 6",
    )?;

    let rows = stmt.query_map([bot_id], |r| {
        let id: i64 = r.get(0)?;
        let kind: String = r.get(1)?;
        let state: String = r.get(2)?;
        let sender: String = r.get(3)?;
        let text: String = r.get(4)?;
        let sender_name: String = r.get(5)?;
        let receiver_name: String = r.get(6)?;
        let (direction, peer) = if sender == bot_id {
            ("outgoing".to_owned(), receiver_name)
        } else {
            ("incoming".to_owned(), sender_name)
        };
        Ok(OpenHandoff {
            id,
            kind,
            direction,
            peer,
            state,
            summary: one_line(&text, 140),
        })
    })?;

    rows.collect()
}

fn load_cards(db: &Connection, bot_id: &str) -> rusqlite::Result<Vec<PendingCard>> {
    let mut stmt = db.prepare_cached(
        "SELECT id, kind, question, options
         FROM bot_cards
         WHERE bot = ?1 AND state = 'open'
         ORDER BY id DESC
         LIMIT 6",
    )?;

    let rows = stmt.query_map([bot_id], |r| {
        let id: i64 = r.get(0)?;
        let kind: String = r.get(1)?;
        let question: String = r.get(2)?;
        let options: Option<String> = r.get(3)?;
        let options = options
            .as_deref()
            .map(|s| one_line(s, 100))
            .filter(|s| !s.is_empty());
        Ok(PendingCard {
            id,
            kind,
            question: one_line(&question, 140),
            options,
        })
    })?;

    rows.collect()
}

fn load_fleet_notes(db: &Connection) -> rusqlite::Result<Vec<String>> {
    let mut stmt = db.prepare_cached(
        "SELECT key, text FROM fleet_notes WHERE length(trim(text)) > 0 ORDER BY updated_ms DESC LIMIT 4",
    )?;
    let rows = stmt.query_map([], |r| {
        let key: String = r.get(0)?;
        let text: String = r.get(1)?;
        Ok(format!("{key}: {}", one_line(&text, 120)))
    })?;
    rows.collect()
}

fn load_history_highlights(
    db: &Connection,
    bot_id: &str,
    agent_name: &str,
) -> rusqlite::Result<Vec<String>> {
    let mut out = Vec::new();
    let mut stmt = db.prepare_cached(
        "SELECT kind, coalesce(code, ''), text
         FROM bot_history
         WHERE bot = ?1 AND length(trim(text)) > 0 AND coalesce(code, '') != 'person_message'
         ORDER BY id DESC
         LIMIT 8",
    )?;
    let bot_rows = stmt
        .query_map([bot_id], |r| {
            let kind: String = r.get(0)?;
            let code: String = r.get(1)?;
            let text: String = r.get(2)?;
            let tag = if code.is_empty() {
                kind
            } else {
                format!("{kind}/{code}")
            };
            Ok(format!("[{tag}] {}", one_line(&text, 150)))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    out.extend(bot_rows);

    // Each identity gets its own indexed lookup. Combining them with OR lets SQLite scan all
    // tasks and replies while the desk holds the shared journal lock.
    let mut jstmt = db.prepare_cached(
        "WITH by_bot AS (
            SELECT id FROM journal WHERE parent_bot_id=?1
              AND kind IN ('task','reply') AND (kind='reply' OR state='sent')
              AND length(trim(text))>0
              AND NOT EXISTS (SELECT 1 FROM helpers h WHERE h.launch=journal.id)
            ORDER BY id DESC LIMIT 4
         ), by_name AS (
            SELECT id FROM journal WHERE agent=?2
              AND kind IN ('task','reply') AND (kind='reply' OR state='sent')
              AND length(trim(text))>0
              AND NOT EXISTS (SELECT 1 FROM helpers h WHERE h.launch=journal.id)
            ORDER BY id DESC LIMIT 4
         ), candidates AS (
            SELECT id FROM by_bot UNION SELECT id FROM by_name
         )
         SELECT journal.kind,journal.text FROM candidates
         JOIN journal ON journal.id=candidates.id ORDER BY journal.id DESC LIMIT 4",
    )?;
    let journal_rows = jstmt
        .query_map(params![bot_id, agent_name], |r| {
            let kind: String = r.get(0)?;
            let text: String = r.get(1)?;
            let clean = if kind == "task" {
                strip_task_envelope(&text)
            } else {
                let trimmed = text.trim();
                if trimmed == super::notes::QUIET {
                    String::new()
                } else {
                    trimmed.to_owned()
                }
            };
            let label = if kind == "task" { "user" } else { "bot" };
            Ok(format!("[{label}] {}", one_line(&clean, 140)))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for item in journal_rows {
        if !item.ends_with("] ") && out.len() < 10 {
            out.push(item);
        }
    }
    Ok(out)
}

fn strip_task_envelope(text: &str) -> String {
    let mut s = text.trim();
    if let Some(rest) = s.strip_prefix("[SwarmHub message #")
        && let Some((_, after)) = rest.split_once("]\n")
    {
        s = after.trim();
    }
    if let Some(at) = s.find("\n\nMy first message:\n") {
        s = s[at + "\n\nMy first message:\n".len()..].trim();
    }
    let dyn_tail = format!("\n\n{}", super::notes::DYNAMIC_LEAD);
    for tail in [dyn_tail.as_str(), "\n\n[Bot Memory:"] {
        if let Some(at) = s.find(tail) {
            s = s[..at].trim();
        }
    }
    super::rotation::sanitize_task(s, "")
}

fn render(bot_name: &str, sections: &Sections, cap: usize) -> (String, bool) {
    let header = format!("[Bot Memory: {}]\n", one_line(bot_name, 64));
    if cap <= header.len() {
        return (clip_utf8(&header, cap), true);
    }

    // Scale section budgets proportionally when caller asks for a smaller cap (e.g. LAUNCH_MAX_BYTES).
    let scale = |budget: usize| ((budget * cap) / MAX_BYTES).max(160);

    let mut rendered_sections: Vec<String> = Vec::new();
    let mut truncated = false;

    if !sections.open_todos.is_empty() {
        rendered_sections.push(format!("{}\n\n", sections.open_todos));
    }

    if let Some(m) = &sections.mission {
        let mut buf = format!("## Mission ({}, cycle {})\n", m.state, m.cycle);
        buf.push_str(&format!("- Objective: {}\n", m.objective));
        if !m.next_step.is_empty() {
            buf.push_str(&format!("- Next: {}\n", m.next_step));
        }
        for note in &m.notes {
            let line = format!("- {note}\n");
            if buf.len() + line.len() > scale(MISSION_BUDGET) {
                truncated = true;
                break;
            }
            buf.push_str(&line);
        }
        rendered_sections.push(buf);
    }

    if !sections.helpers.is_empty() {
        let mut buf = String::from("## Helpers\n");
        for h in &sections.helpers {
            let line = format!("- {} ({}, {}): {}\n", h.name, h.difficulty, h.status, h.summary);
            if buf.len() + line.len() > scale(HELPERS_BUDGET) {
                truncated = true;
                break;
            }
            buf.push_str(&line);
        }
        rendered_sections.push(buf);
    }

    if !sections.handoffs.is_empty() || !sections.cards.is_empty() {
        let mut buf = String::from("## Open Hand-offs & Cards\n");
        let budget = scale(OPEN_ITEMS_BUDGET);
        for ho in &sections.handoffs {
            let line = format!(
                "- {} #{} ({} {}, {}): {}\n",
                ho.kind, ho.id, ho.direction, ho.peer, ho.state, ho.summary
            );
            if buf.len() + line.len() > budget {
                truncated = true;
                break;
            }
            buf.push_str(&line);
        }
        for card in &sections.cards {
            let opts = card
                .options
                .as_deref()
                .map(|o| format!(" [options: {o}]"))
                .unwrap_or_default();
            let line = format!("- {} card #{}: {}{opts}\n", card.kind, card.id, card.question);
            if buf.len() + line.len() > budget {
                truncated = true;
                break;
            }
            buf.push_str(&line);
        }
        rendered_sections.push(buf);
    }

    if !sections.facts.is_empty() || !sections.history.is_empty() {
        let mut buf = String::from("## Key Facts & Recent Highlights\n");
        let budget = scale(HIGHLIGHTS_BUDGET);
        for fact in &sections.facts {
            let line = format!("- [fleet] {fact}\n");
            if buf.len() + line.len() > budget {
                truncated = true;
                break;
            }
            buf.push_str(&line);
        }
        for item in &sections.history {
            let line = format!("- {item}\n");
            if buf.len() + line.len() > budget {
                truncated = true;
                break;
            }
            buf.push_str(&line);
        }
        rendered_sections.push(buf);
    }

    let mut out = String::with_capacity(cap.min(2048));
    out.push_str(&header);
    if rendered_sections.is_empty() {
        out.push_str("(No active mission, helpers, open hand-offs, cards, or recent highlights.)\n");
    } else {
        for section in rendered_sections {
            if out.len() + section.len() <= cap {
                out.push_str(&section);
            } else {
                let remaining = cap.saturating_sub(out.len());
                if remaining >= 32 {
                    out.push_str(&clip_utf8(&section, remaining));
                }
                truncated = true;
                break;
            }
        }
    }

    if out.len() > cap {
        out = clip_utf8(&out, cap);
        truncated = true;
    }

    (out, truncated)
}

pub(crate) fn one_line(text: &str, max_chars: usize) -> String {
    let mut collapsed = String::new();
    let mut chars = 0usize;
    let mut prev_ws = false;
    for ch in text.trim().chars() {
        if ch.is_whitespace() {
            if !prev_ws && !collapsed.is_empty() {
                if chars + 1 >= max_chars {
                    collapsed.push('…');
                    return collapsed;
                }
                collapsed.push(' ');
                chars += 1;
                prev_ws = true;
            }
        } else {
            if chars + 1 >= max_chars {
                collapsed.push('…');
                return collapsed;
            }
            collapsed.push(ch);
            chars += 1;
            prev_ws = false;
        }
    }
    collapsed
}

pub(crate) fn clip_utf8(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    const ELLIPSIS: &str = "…";
    if max_bytes <= ELLIPSIS.len() {
        let mut end = max_bytes;
        while end > 0 && !text.is_char_boundary(end) {
            end -= 1;
        }
        return text[..end].to_owned();
    }
    let mut end = max_bytes - ELLIPSIS.len();
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{ELLIPSIS}", text[..end].trim_end())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bots::{Registration, register};
    use crate::history::History;

    fn test_history() -> (tempfile::TempDir, History) {
        let dir = tempfile::tempdir().unwrap();
        let history = History::open_at(&dir.path().join("data")).unwrap();
        (dir, history)
    }

    fn seed_bot(db: &Connection, id: &str, name: &str) {
        let reg = Registration {
            id: id.into(),
            name: Some(name.into()),
            agent_name: Some(id.to_ascii_lowercase()),
            main: Some(false),
            template: Some("swarmhub-codex".into()),
            model: Some("gpt-6.2-sol".into()),
            instructions: Some("Be helpful.".into()),
            projects: Some(vec![]),
            may_message: Some(true),
            takes_messages: Some(true),
            takes_initiative: Some(true),
            sleeping: Some(false),
            notifications: Some(true),
            fallback: Some(true),
            mission: None,
            base_revision: None,
            base: None,
            expected_tool_review: false,
            verified_role: None,
        };
        register(db, &reg, 1_000).unwrap().unwrap();
    }

    #[test]
    fn memory_builder_includes_mission_notes_helpers_handoffs_cards_and_history() {
        let (_dir, history) = test_history();
        let db = history.db().unwrap();
        seed_bot(&db, "bot-ada", "Ada");
        seed_bot(&db, "bot-bob", "Bob");

        // (a) Active mission + mission notes
        db.execute(
            "INSERT INTO bot_missions (id, bot, objective, state, interval_seconds, cycle, next_ms, next_step, report_due_ms, created_ms, updated_ms)
             VALUES (1, 'bot-ada', 'Ship Fast Front Desk v1', 'active', 3600, 4, 9000, 'Verify SSE streaming', 99000, 1000, 2000)",
            [],
        )
        .unwrap();
        db.execute(
            "INSERT INTO bot_mission_log (mission, cycle, kind, text, at_ms)
             VALUES (1, 4, 'note', 'Gemini SSE works with x-goog-api-key header', 2100)",
            [],
        )
        .unwrap();

        // (b) Live & recently finished helpers
        db.execute(
            "INSERT INTO journal (id, launch_key, parent_bot_id, core_id, agent, kind, state, text, at_ms)
             VALUES (10, 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', 'bot-ada', 'c1', 'ada', 'task', 'sent', 'parent', 1000)",
            [],
        )
        .unwrap();
        db.execute(
            "INSERT INTO journal (id, launch_key, core_id, agent, kind, state, text, at_ms)
             VALUES (11, 'bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb', 'c1', 'helper-1', 'task', 'sent', 'Audit SQLite indices', 1500)",
            [],
        )
        .unwrap();
        db.execute(
            "INSERT INTO helpers (launch, parent_key, name, difficulty, template, model)
             VALUES (11, 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', 'sql-auditor', 'medium', 'swarmhub-codex', 'gpt-6.2-sol')",
            [],
        )
        .unwrap();
        db.execute(
            "INSERT INTO journal (id, launch_key, core_id, agent, kind, state, text, at_ms)
             VALUES (12, 'cccccccccccccccccccccccccccccccc', 'c1', 'helper-2', 'task', 'sent', 'Run benchmark suite', 1600)",
            [],
        )
        .unwrap();
        db.execute(
            "INSERT INTO helpers (launch, parent_key, name, difficulty, template, model)
             VALUES (12, 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', 'bench-runner', 'easy', 'swarmhub-codex', 'gpt-6.2-sol')",
            [],
        )
        .unwrap();
        db.execute(
            "INSERT INTO journal (reply_for, core_id, agent, kind, state, text, at_ms)
             VALUES ('cccccccccccccccccccccccccccccccc', 'c1', 'helper-2', 'reply', 'received', 'All 12 benchmarks passed in 420ms', 1700)",
            [],
        )
        .unwrap();

        // (c) Open hand-off & pending choice card
        db.execute(
            "INSERT INTO bot_work (id, started_by, owner, origin, chain, state, started_ms)
             VALUES (1, 'bot-ada', 'bot-bob', 'bot-ada', '[]', 'open', 1800)",
            [],
        )
        .unwrap();
        db.execute(
            "INSERT INTO bot_messages (id, work, kind, sender, receiver, text, state, sent_ms)
             VALUES (1, 1, 'handoff', 'bot-ada', 'bot-bob', 'Please deploy staging build 42', 'open', 1800)",
            [],
        )
        .unwrap();
        db.execute(
            "INSERT INTO bot_cards (id, bot, launch_key, reply, card, kind, question, options, posted_ms, state, created_ms)
             VALUES (1, 'bot-ada', 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', 99, 0, 'choice', 'Roll out to canary?', 'Yes, Wait', 1900, 'open', 1900)",
            [],
        )
        .unwrap();

        // (d) Recent bot_history highlight
        db.execute(
            "INSERT INTO bot_history (bot, kind, code, text, at_ms)
             VALUES ('bot-ada', 'said', 'fast_desk', 'Answered latency question directly', 2200)",
            [],
        )
        .unwrap();

        let snap = build(&db, "bot-ada").unwrap().expect("snapshot present");
        assert!(snap.bytes <= MAX_BYTES, "bytes {} exceeded {}", snap.bytes, MAX_BYTES);
        assert_eq!(snap.bytes, snap.text.len());
        assert!(snap.text.contains("Ship Fast Front Desk v1"));
        assert!(snap.text.contains("Gemini SSE works with x-goog-api-key header"));
        assert!(snap.text.contains("sql-auditor"));
        assert!(snap.text.contains("running"));
        assert!(snap.text.contains("bench-runner"));
        assert!(snap.text.contains("finished"));
        assert!(snap.text.contains("All 12 benchmarks passed in 420ms"));
        assert!(snap.text.contains("Please deploy staging build 42"));
        assert!(snap.text.contains("Roll out to canary?"));
        assert!(snap.text.contains("Answered latency question directly"));
    }

    #[test]
    fn memory_builder_hard_caps_at_4096_bytes_with_unicode_and_redacts_secrets() {
        let (_dir, history) = test_history();
        let db = history.db().unwrap();
        seed_bot(&db, "bot-heavy", "Heavy 🚀 Bot");

        let huge_mission = "🚀 ".repeat(1000);
        db.execute(
            "INSERT INTO bot_missions (id, bot, objective, state, interval_seconds, cycle, next_ms, next_step, report_due_ms, created_ms, updated_ms)
             VALUES (1, 'bot-heavy', ?1, 'active', 3600, 99, 9000, ?1, 99000, 1000, 2000)",
            [&huge_mission],
        )
        .unwrap();
        for i in 0..12 {
            let note = format!("Note {i}: {}", "日本語テスト ".repeat(80));
            db.execute(
                "INSERT INTO bot_mission_log (mission, cycle, kind, text, at_ms) VALUES (1, 99, 'note', ?1, ?2)",
                params![note, 2000 + i],
            )
            .unwrap();
        }
        for i in 0..12 {
            let line = format!("History entry {i}: {}", "alpha beta gamma ".repeat(40));
            db.execute(
                "INSERT INTO bot_history (bot, kind, text, at_ms) VALUES ('bot-heavy', 'said', ?1, ?2)",
                params![line, 2500 + i],
            )
            .unwrap();
        }
        let secret_line = format!(
            "Remember key {}",
            concat!("AI", "za", "SyA1b2C3d4E5f6G7h8I9j0K1l2M3n4O5p6Q")
        );
        db.execute(
            "INSERT INTO bot_history (bot, kind, text, at_ms) VALUES ('bot-heavy', 'notice', ?1, 3000)",
            [&secret_line],
        )
        .unwrap();

        let snap = build(&db, "bot-heavy").unwrap().expect("snapshot present");
        assert!(snap.bytes <= MAX_BYTES, "bytes {} > {}", snap.bytes, MAX_BYTES);
        assert!(snap.text.len() <= MAX_BYTES);
        assert!(snap.text.is_char_boundary(snap.text.len()));
        assert!(
            !snap.text.contains(concat!("AI", "za", "SyA1b2C3d4E5f6")),
            "Google API key must be masked in bot memory: {}",
            snap.text
        );
        assert!(snap.text.contains("[secret hidden: Google API key"));

        let launch_snap = compact_for_launch(&db, "bot-heavy").unwrap().unwrap();
        assert!(launch_snap.len() <= LAUNCH_MAX_BYTES);
    }

    #[test]
    fn unknown_bot_returns_none() {
        let (_dir, history) = test_history();
        let db = history.db().unwrap();
        assert!(build(&db, "does-not-exist").unwrap().is_none());
    }
}
