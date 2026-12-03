//! Fleet notes: short facts every bot sees on its next turn, once per change.

use rusqlite::{Connection, OptionalExtension, params};

const RENDER_LIMIT: usize = 2048;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Note {
    pub(crate) key: String,
    pub(crate) text: String,
    pub(crate) author: String,
    pub(crate) updated_ms: i64,
}

pub(crate) fn list(db: &Connection) -> rusqlite::Result<Vec<Note>> {
    let mut statement =
        db.prepare("SELECT key,text,author,updated_ms FROM fleet_notes ORDER BY key")?;
    statement
        .query_map([], |row| {
            Ok(Note {
                key: row.get(0)?,
                text: row.get(1)?,
                author: row.get(2)?,
                updated_ms: row.get(3)?,
            })
        })?
        .collect()
}

/// The notes this launch has not seen since they last changed, as one line.
/// Records that the launch has now seen them.
pub(crate) fn changed_for(
    db: &Connection,
    launch: &str,
    _now: i64,
) -> rusqlite::Result<Option<String>> {
    let seen: Option<(i64, String)> = db
        .query_row(
            "SELECT seen_ms,seen_key FROM fleet_note_seen WHERE launch=?1",
            [launch],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let mut notes = list(db)?;
    notes.sort_by(|a, b| (a.updated_ms, &a.key).cmp(&(b.updated_ms, &b.key)));
    let (changed, unchanged): (Vec<_>, Vec<_>) = notes
        .into_iter()
        .partition(|note| {
            seen.as_ref()
                .is_none_or(|(ms, key)| (note.updated_ms, note.key.as_str()) > (*ms, key.as_str()))
        });
    if changed.is_empty() {
        return Ok(None);
    }
    let (line, shown) = render(&changed, unchanged.len());
    // Seen position is the last note shown in (updated_ms, key) order, so what
    // the cap omitted stays changed for the next turn.
    let last = &changed[shown - 1];
    db.execute(
        "INSERT INTO fleet_note_seen(launch,seen_ms,seen_key) VALUES(?1,?2,?3)
         ON CONFLICT(launch) DO UPDATE SET seen_ms=excluded.seen_ms,seen_key=excluded.seen_key",
        params![launch, last.updated_ms, last.key],
    )?;
    Ok(Some(line))
}

fn remark(unchanged: usize, omitted: usize) -> String {
    let mut parts = Vec::new();
    if unchanged > 0 {
        parts.push(format!("{unchanged} unchanged fleet notes"));
    }
    if omitted > 0 {
        parts.push(format!("{omitted} more changed notes not shown"));
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!(" ({}; \"bot fleet-note list\" shows them.)", parts.join("; "))
    }
}

fn render(changed: &[Note], unchanged: usize) -> (String, usize) {
    for shown in (1..=changed.len()).rev() {
        let body = changed[..shown]
            .iter()
            .map(|note| format!("{}: {}", note.key, note.text))
            .collect::<Vec<_>>()
            .join("; ");
        let line = format!(
            "Fleet notes: {body}.{}",
            remark(unchanged, changed.len() - shown)
        );
        if line.len() <= RENDER_LIMIT {
            return (line, shown);
        }
    }
    // Even one note is too long for the budget: say that notes exist.
    (format!("Fleet notes:{}", remark(unchanged, changed.len())), changed.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bots::testing;

    fn put(db: &Connection, key: &str, text: &str, at: i64) {
        db.execute(
            "INSERT INTO fleet_notes(key,text,author,updated_ms) VALUES(?1,?2,'t',?3)
             ON CONFLICT(key) DO UPDATE SET text=excluded.text,updated_ms=excluded.updated_ms",
            params![key, text, at],
        )
        .unwrap();
    }

    #[test]
    fn a_new_launch_sees_every_note_once() {
        let (_scratch, history) = testing::journal(&["Main"]);
        let db = history.db().unwrap();
        put(&db, "alpha", "one", 10);
        put(&db, "beta", "two", 11);
        let first = changed_for(&db, "L1", 100).unwrap().unwrap();
        assert!(first.contains("alpha: one") && first.contains("beta: two"));
        assert_eq!(changed_for(&db, "L1", 101).unwrap(), None);
    }

    #[test]
    fn only_changed_notes_are_shown_again() {
        let (_scratch, history) = testing::journal(&["Main"]);
        let db = history.db().unwrap();
        put(&db, "alpha", "one", 10);
        put(&db, "beta", "two", 11);
        changed_for(&db, "L1", 100).unwrap();
        put(&db, "beta", "three", 200);
        let again = changed_for(&db, "L1", 300).unwrap().unwrap();
        assert!(again.contains("beta: three") && !again.contains("alpha"));
        assert!(again.contains("(1 unchanged fleet notes"));
    }

    #[test]
    fn rendering_is_capped_on_a_note_boundary() {
        let (_scratch, history) = testing::journal(&["Main"]);
        let db = history.db().unwrap();
        for index in 0..20 {
            put(&db, &format!("k{index:02}"), &"x".repeat(300), 10);
        }
        let line = changed_for(&db, "L1", 100).unwrap().unwrap();
        assert!(line.len() <= 2048, "{}", line.len());
        let end = line.rfind(&"x".repeat(300)).unwrap() + 300;
        let (body, rest) = line.split_at(end);
        assert!(body.starts_with("Fleet notes: k00: "));
        assert!(rest.starts_with(". (") && rest.contains("more changed notes not shown"));
    }

    #[test]
    fn omitted_notes_come_on_the_next_turn() {
        let (_scratch, history) = testing::journal(&["Main"]);
        let db = history.db().unwrap();
        for index in 0..20 {
            put(&db, &format!("k{index:02}"), &"x".repeat(300), 10 + index);
        }
        let first = changed_for(&db, "L1", 1000).unwrap().unwrap();
        assert!(first.contains("k00: ") && !first.contains("k19: "));
        let mut shown = first.matches("xxx").count() / 100;
        let mut turns = 1;
        while let Some(next) = changed_for(&db, "L1", 1000).unwrap() {
            shown += next.matches("xxx").count() / 100;
            turns += 1;
            assert!(turns < 10);
        }
        assert_eq!(shown, 20);
        assert!(turns >= 3);
        assert_eq!(changed_for(&db, "L1", 1000).unwrap(), None);
    }

    #[test]
    fn notes_sharing_one_millisecond_are_each_shown_exactly_once() {
        let (_scratch, history) = testing::journal(&["Main"]);
        let db = history.db().unwrap();
        for index in 0..20 {
            put(&db, &format!("k{index:02}"), &"x".repeat(300), 10);
        }
        let mut keys = Vec::new();
        while let Some(line) = changed_for(&db, "L1", 1000).unwrap() {
            for index in 0..20 {
                if line.contains(&format!("k{index:02}: ")) {
                    keys.push(index);
                }
            }
            assert!(keys.len() <= 20);
        }
        assert_eq!(keys, (0..20).collect::<Vec<_>>());
        assert_eq!(changed_for(&db, "L1", 1000).unwrap(), None);
    }
}
