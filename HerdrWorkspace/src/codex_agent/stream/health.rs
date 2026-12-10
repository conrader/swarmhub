use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Health {
    pub reference: String,
    pub state: State,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attempt: Option<(u32, u32)>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum State {
    Running,
    Reconnecting,
    Recovered,
    Failed,
    ConnectionFailed,
}

impl Health {
    pub(crate) fn valid(&self) -> bool {
        reference_valid(&self.reference)
            && self.attempt.is_none_or(|(attempt, total)| {
                self.state == State::Reconnecting && attempt > 0 && attempt <= total
            })
    }
}

fn reference_valid(reference: &str) -> bool {
    reference.len() == 36 && crate::validate_turn_reference(reference).is_ok()
}

/// Only recognize a reference in the first input of a Codex turn. No user text or
/// provider diagnostics are sent to the workspace.
fn reference(item: &Value) -> Option<String> {
    if item["type"] != "userMessage" { return None; }
    item["content"].as_array()?.iter().filter_map(|part| part["text"].as_str())
        .flat_map(str::lines)
        .filter_map(|line| line.strip_prefix("[SwarmHub turn ")?.strip_suffix(']'))
        .find(|value| reference_valid(value))
        .map(str::to_owned)
}

fn connection_error(error: &Value) -> bool {
    let info = &error["codexErrorInfo"];
    ["httpConnectionFailed", "responseStreamConnectionFailed", "responseStreamDisconnected",
        "responseTooManyFailedAttempts"].iter().any(|key| info.get(*key).is_some())
}

fn attempt(message: &str) -> Option<(u32, u32)> {
    let (a, b) = message.strip_prefix("Reconnecting... ")?.split_once('/')?;
    if !a.bytes().chain(b.bytes()).all(|byte| byte.is_ascii_digit()) { return None; }
    let (a, b) = (a.parse().ok()?, b.parse().ok()?);
    (a > 0 && a <= b).then_some((a, b))
}

#[derive(Default)]
pub(super) struct Turn {
    pub id: String,
    reference: Option<String>,
    first_input_seen: bool,
    started: bool,
    terminal_connection_error: bool,
    state: Option<(State, Option<(u32, u32)>)>,
    last_sent: Option<Health>,
    finished: bool,
}

impl Turn {
    pub(super) fn new(id: &str) -> Self {
        Self { id: id.to_owned(), ..Self::default() }
    }

    pub(super) fn input(&mut self, item: &Value) {
        if self.first_input_seen || item["type"] != "userMessage" { return; }
        self.first_input_seen = true;
        self.reference = reference(item);
    }

    pub(super) fn items(&mut self, turn: &Value) {
        if let Some(first) = turn["items"].as_array().into_iter().flatten()
            .find(|item| item["type"] == "userMessage")
        {
            self.input(first);
        }
    }

    pub(super) fn needs_input(&self) -> bool { !self.first_input_seen }

    pub(super) fn observe(&mut self, method: &str, params: &Value) {
        if self.finished { return; }
        match method {
            "turn/started" => {
                self.started = true;
                self.items(&params["turn"]);
            }
            "item/completed" if self.started => self.input(&params["item"]),
            "error" if params["willRetry"] == false => {
                self.terminal_connection_error |= connection_error(&params["error"]);
            }
            "error" if params["willRetry"] == true => {
                let error = &params["error"];
                let message = error["message"].as_str().unwrap_or_default();
                if connection_error(error) || message.starts_with("Reconnecting...") {
                    self.state = Some((State::Reconnecting, attempt(message)));
                }
            }
            "item/agentMessage/delta" | "item/reasoning/summaryTextDelta" if self.state.is_some_and(|(state, _)| state == State::Reconnecting)
                && params["delta"].as_str().is_some_and(|s| !s.is_empty()) =>
            {
                self.state = Some((State::Recovered, None));
            }
            "turn/completed" => self.read(&params["turn"]),
            _ => {}
        }
    }

    pub(super) fn read(&mut self, turn: &Value) {
        self.items(turn);
        if self.finished { return; }
        match turn["status"].as_str() {
            Some("completed") => self.state = Some((State::Recovered, None)),
            Some("failed") => {
                let connection = self.terminal_connection_error || connection_error(&turn["error"]);
                self.state = Some((if connection { State::ConnectionFailed } else { State::Failed }, None));
            }
            Some("interrupted") => {
                if self.state.is_some_and(|(state, _)| state == State::Reconnecting) {
                    self.state = Some((State::Failed, None));
                }
            }
            _ => return,
        }
        self.finished = true;
    }

    pub(super) fn update(&self) -> Option<Health> {
        let reference = self.reference.as_ref()?;
        let (state, attempt) = self.state.unwrap_or((State::Running, None));
        if self.last_sent.as_ref().is_some_and(|old| old.state == state && old.attempt == attempt) { return None; }
        Some(Health { reference: reference.clone(), state, attempt })
    }

    pub(super) fn sent(&mut self, update: Health) { self.last_sent = Some(update); }
}
