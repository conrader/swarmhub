//! Live checklist steps reported by running agents (`update_steps`, `TodoWrite`, `update_plan`, `write_todos`).

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub(crate) const MAX_STEPS: usize = 32;
pub(crate) const MAX_TITLE_CHARS: usize = 200;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct TodoStep {
    pub title: String,
    pub status: String,
}

/// Normalizes agent-specific checklist step statuses to:
/// `"pending" | "in_progress" | "done" | "skipped" | "failed"`.
pub(crate) fn normalize_status(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "completed" | "done" | "finished" => "done",
        "in_progress" | "inprogress" | "running" | "working" => "in_progress",
        "skipped" | "cancelled" | "canceled" => "skipped",
        "failed" | "error" => "failed",
        _ => "pending",
    }
}

pub(crate) fn clean_title(raw: &str) -> Option<String> {
    let plain: String = raw
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let plain = plain.trim();
    if plain.is_empty() {
        return None;
    }
    if plain.chars().count() <= MAX_TITLE_CHARS {
        return Some(plain.to_owned());
    }
    let mut cut: String = plain.chars().take(MAX_TITLE_CHARS - 1).collect();
    cut.push('…');
    Some(cut)
}

fn extract_items(input: &Value, field: &str) -> Option<Vec<Value>> {
    match input.get(field)? {
        Value::Array(items) => Some(items.clone()),
        // Antigravity's transcript.jsonl encodes `args.steps` as a JSON string.
        Value::String(raw) => serde_json::from_str::<Vec<Value>>(raw).ok(),
        _ => None,
    }
}

fn parse_items(items: &[Value], title_keys: &[&str]) -> Vec<TodoStep> {
    let mut out = Vec::new();
    for item in items {
        if out.len() >= MAX_STEPS {
            break;
        }
        let Some(raw_title) = title_keys
            .iter()
            .find_map(|key| item.get(*key).and_then(Value::as_str))
        else {
            continue;
        };
        let Some(title) = clean_title(raw_title) else {
            continue;
        };
        let status = item
            .get("status")
            .and_then(Value::as_str)
            .map(normalize_status)
            .unwrap_or("pending")
            .to_owned();
        out.push(TodoStep { title, status });
    }
    out
}

/// Parses checklist steps from a supported tool call input:
/// - Antigravity `update_steps`: `{"steps": [{"title": "...", "status": "..."}]}`
/// - Claude `TodoWrite`: `{"todos": [{"content": "...", "status": "..."}]}` (also accepts `title`)
/// - Codex `update_plan`: `{"plan": [{"step": "...", "status": "..."}]}` (also accepts `title`)
/// - Gemini `write_todos`: `{"todos": [{"description": "...", "status": "..."}]}` (also accepts `content` / `title`)
pub(crate) fn parse_tool_steps(tool_name: &str, input: &Value) -> Option<Vec<TodoStep>> {
    let (field, title_keys): (&str, &[&str]) = match tool_name.trim().to_ascii_lowercase().as_str()
    {
        "update_steps" => ("steps", &["title"]),
        "todowrite" => ("todos", &["content", "title"]),
        "update_plan" => ("plan", &["step", "title"]),
        "write_todos" => ("todos", &["description", "content", "title"]),
        _ => return None,
    };
    let items = extract_items(input, field)?;
    Some(parse_items(&items, title_keys))
}

pub(crate) fn valid_steps(steps: &[TodoStep]) -> bool {
    steps.len() <= MAX_STEPS
        && steps.iter().all(|step| {
            !step.title.trim().is_empty()
                && step.title.chars().count() <= MAX_TITLE_CHARS
                && !step.title.chars().any(char::is_control)
                && matches!(
                    step.status.as_str(),
                    "pending" | "in_progress" | "done" | "skipped" | "failed"
                )
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn normalizes_all_status_variants() {
        for (raw, expected) in [
            ("completed", "done"),
            ("DONE", "done"),
            ("finished", "done"),
            ("in_progress", "in_progress"),
            ("inProgress", "in_progress"),
            ("running", "in_progress"),
            ("working", "in_progress"),
            ("skipped", "skipped"),
            ("cancelled", "skipped"),
            ("canceled", "skipped"),
            ("failed", "failed"),
            ("ERROR", "failed"),
            ("pending", "pending"),
            ("queued", "pending"),
            ("", "pending"),
        ] {
            assert_eq!(normalize_status(raw), expected, "raw={raw}");
        }
    }

    #[test]
    fn parses_all_four_agent_formats() {
        let agy_direct = parse_tool_steps(
            "update_steps",
            &json!({"steps": [
                {"title": "Merge Wave 2", "status": "done"},
                {"title": "Deploy herdr", "status": "in_progress"}
            ]}),
        )
        .unwrap();
        assert_eq!(
            agy_direct,
            vec![
                TodoStep { title: "Merge Wave 2".into(), status: "done".into() },
                TodoStep { title: "Deploy herdr".into(), status: "in_progress".into() },
            ]
        );

        // Antigravity transcript.jsonl encodes `steps` as a JSON string.
        let agy_encoded = parse_tool_steps(
            "update_steps",
            &json!({"steps": "[{\"status\":\"in_progress\",\"title\":\"Build release\"},{\"status\":\"pending\",\"title\":\"Verify\"}]"}),
        )
        .unwrap();
        assert_eq!(
            agy_encoded,
            vec![
                TodoStep { title: "Build release".into(), status: "in_progress".into() },
                TodoStep { title: "Verify".into(), status: "pending".into() },
            ]
        );

        let claude = parse_tool_steps(
            "TodoWrite",
            &json!({"todos": [
                {"content": "Write tests", "status": "completed"},
                {"title": "Fallback title", "status": "working"}
            ]}),
        )
        .unwrap();
        assert_eq!(
            claude,
            vec![
                TodoStep { title: "Write tests".into(), status: "done".into() },
                TodoStep { title: "Fallback title".into(), status: "in_progress".into() },
            ]
        );

        let codex = parse_tool_steps(
            "update_plan",
            &json!({"plan": [
                {"step": "Inspect schema", "status": "completed"},
                {"step": "Implement route", "status": "inProgress"},
                {"title": "Fallback step", "status": "canceled"}
            ]}),
        )
        .unwrap();
        assert_eq!(
            codex,
            vec![
                TodoStep { title: "Inspect schema".into(), status: "done".into() },
                TodoStep { title: "Implement route".into(), status: "in_progress".into() },
                TodoStep { title: "Fallback step".into(), status: "skipped".into() },
            ]
        );

        let gemini = parse_tool_steps(
            "write_todos",
            &json!({"todos": [
                {"description": "Check logs", "status": "finished"},
                {"content": "Fix bug", "status": "error"},
                {"title": "Commit", "status": "pending"}
            ]}),
        )
        .unwrap();
        assert_eq!(
            gemini,
            vec![
                TodoStep { title: "Check logs".into(), status: "done".into() },
                TodoStep { title: "Fix bug".into(), status: "failed".into() },
                TodoStep { title: "Commit".into(), status: "pending".into() },
            ]
        );

        assert!(parse_tool_steps("Bash", &json!({"command": "ls"})).is_none());
    }

    #[test]
    fn clamps_step_count_trims_and_caps_titles_and_ignores_empty() {
        let mut raw_steps = vec![
            json!({"title": "   ", "status": "pending"}),
            json!({"title": "\n\t", "status": "done"}),
            json!({"title": format!("  {}\nmore  ", "x".repeat(250)), "status": "running"}),
        ];
        for i in 0..40 {
            raw_steps.push(json!({"title": format!("Step {i}"), "status": "pending"}));
        }
        let parsed = parse_tool_steps("update_steps", &json!({"steps": raw_steps})).unwrap();
        assert_eq!(parsed.len(), MAX_STEPS);
        assert_eq!(parsed[0].title.chars().count(), MAX_TITLE_CHARS);
        assert!(parsed[0].title.ends_with('…'));
        assert_eq!(parsed[0].status, "in_progress");
        assert_eq!(parsed[1].title, "Step 0");
        assert!(valid_steps(&parsed));
    }
}
