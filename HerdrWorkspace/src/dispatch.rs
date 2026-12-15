//! Single-call compatibility adapter. Policy, reviewed sends, OpenCode, Codex
//! steering and any existing recovery writes stay with their current owners.
use crate::core::{Core, Delivery, Failure, Terminal, TerminalSend};
use std::{io::Write, time::Duration};

// Compatibility reader/writer ships before any live claims use it.
#[allow(dead_code)]
pub(crate) mod attempts;
#[cfg(test)]
mod fixtures;

pub(crate) trait TurnTransport {
    async fn submit(
        &self,
        agent: &Terminal,
        text: &str,
        guard: Option<&str>,
    ) -> Result<TerminalSend, Failure>;
    async fn steer(&self, agent: &Terminal, text: &str) -> Result<TerminalSend, Failure>;
    async fn interrupt_turn(&self, agent: &Terminal) -> Result<String, Failure>;
    /// Snapshot only. Never invoke recover_send here, as it can write.
    #[allow(dead_code)]
    async fn reconcile(&self, agent: &Terminal) -> Result<Terminal, Failure>;
}

impl TurnTransport for Core {
    async fn submit(
        &self,
        agent: &Terminal,
        text: &str,
        guard: Option<&str>,
    ) -> Result<TerminalSend, Failure> {
        self.send_terminal(agent, text, guard).await
    }
    async fn steer(&self, agent: &Terminal, text: &str) -> Result<TerminalSend, Failure> {
        self.send_if_working(agent, text).await
    }
    async fn interrupt_turn(&self, agent: &Terminal) -> Result<String, Failure> {
        self.interrupt(agent).await
    }
    async fn reconcile(&self, agent: &Terminal) -> Result<Terminal, Failure> {
        let current = self.agent(&agent.address, agent.created_ms).await?;
        if current.launch_key() != agent.launch_key() {
            return Err(Failure::Missing);
        }
        Ok(current)
    }
}

/// No transport handle, task text or journal access. Legacy start hints
/// cannot acknowledge an attempt. Elapsed includes warm readiness waits.
fn shadow_decision(result: &Result<Delivery, Failure>) -> &'static str {
    match result {
        Ok(d) if d.started == Some(true) => "start_observed",
        Err(error)
            if matches!(
                crate::delivery_failure(error).0,
                crate::history::State::NotSent
            ) =>
        {
            "not_sent"
        }
        _ => "reconcile",
    }
}

pub(crate) fn observe_legacy(
    agent: &Terminal,
    result: &Result<Delivery, Failure>,
    elapsed: Duration,
) {
    if std::env::var_os("SWARMHUB_DISPATCH_SHADOW").as_deref() != Some(std::ffi::OsStr::new("1")) {
        return;
    }
    let provider = match agent.template.as_deref() {
        Some(name @ ("codex" | "antigravity" | "opencode")) => name,
        _ => "other",
    };
    let _ = writeln!(
        std::io::stderr(),
        "dispatch_shadow provider={provider} decision={} legacy_wait_us={}",
        shadow_decision(result),
        elapsed.as_micros()
    );
}
pub(crate) mod structured;
