//! On-demand Browser Box 2FA / page-change watcher.
//!
//! Runs with zero idle overhead: no background task exists unless a watch is armed via
//! `browser_watch_page` or `browser_hand_to_person` (auto-watch). When armed, it polls the
//! existing Browser Box CDP session (`keys::AuthenticatorHandle`) with strictly read-only
//! checks, debounces multi-hop OAuth/2FA redirects, pauses whenever the person holds manual
//! Take Control, cancels on manual Hand Back / subsequent bot browser actions / box stop,
//! and fires at most once with a secret-redacted `[From SwarmHub]` wake notice.

use super::{
    Boxes,
    keys::{self, PageProbeOutcome, PageProbeQuery},
    secrets,
};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::{
    sync::oneshot,
    time::Instant,
};

pub(crate) const DEFAULT_TIMEOUT_SECS: u64 = 600;
pub(crate) const MIN_TIMEOUT_SECS: u64 = 15;
pub(crate) const MAX_TIMEOUT_SECS: u64 = 1800;

pub(crate) const POLL_INTERVAL: Duration = Duration::from_millis(1500);
pub(crate) const SETTLE_DEBOUNCE: Duration = Duration::from_millis(1500);
pub(crate) const MAX_SETTLE_WAIT: Duration = Duration::from_millis(4500);

const MAX_REASON_CHARS: usize = 300;
const MAX_TITLE_CHARS: usize = 120;
const MAX_URL_FALLBACK_CHARS: usize = 200;

const SAFE_FALLBACK_WAKE_RELEASED: &str = "[From SwarmHub] Browser Box page change detected and the waiting-for-person hold has been released. Immediately inspect the page with browser_snapshot and continue your task without waiting for the person to reply.";
const SAFE_FALLBACK_WAKE_HELD: &str = "[From SwarmHub] Browser Box page change detected. The waiting-for-person hold (if active) was NOT released; inspect read-only with browser_tabs(action=\"list\") or browser_snapshot, or wait for the person's reply or handback.";
const SAFE_FALLBACK_TIMEOUT: &str = "[From SwarmHub] Browser Box page watch timed out without detecting the expected change. Check in with the person or inspect the page (browser_snapshot) before proceeding.";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct WatchTimings {
    pub(crate) poll_interval: Duration,
    pub(crate) settle_debounce: Duration,
    pub(crate) max_settle_wait: Duration,
}

impl Default for WatchTimings {
    fn default() -> Self {
        Self {
            poll_interval: POLL_INTERVAL,
            settle_debounce: SETTLE_DEBOUNCE,
            max_settle_wait: MAX_SETTLE_WAIT,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct WatchSpec {
    pub(crate) reason: Option<String>,
    pub(crate) url_contains: Option<String>,
    pub(crate) url_not_contains: Option<String>,
    pub(crate) text_appears: Option<String>,
    pub(crate) text_gone: Option<String>,
    pub(crate) on_reload: Option<bool>,
    pub(crate) on_dom_change: Option<bool>,
    pub(crate) clear_waiting: Option<super::WaitingForPerson>,
    pub(crate) timeout: Duration,
    pub(crate) notify_on_timeout: bool,
    pub(crate) tab_index: Option<u64>,
}

impl WatchSpec {
    pub(crate) fn has_explicit_predicates(&self) -> bool {
        self.url_contains.is_some()
            || self.url_not_contains.is_some()
            || self.text_appears.is_some()
            || self.text_gone.is_some()
    }

    /// Whether same-URL full-page reloads (`performance.timeOrigin` changes) should wake the bot.
    /// Defaults to `true` when no narrower explicit URL/text predicate overrides it.
    pub(crate) fn watch_reload(&self) -> bool {
        self.on_reload.unwrap_or_else(|| !self.has_explicit_predicates())
    }

    /// Whether same-URL SPA content-hash or iframe signature changes should wake the bot.
    /// Defaults to `true` when no narrower explicit URL/text predicate overrides it.
    pub(crate) fn watch_dom_change(&self) -> bool {
        self.on_dom_change
            .unwrap_or_else(|| !self.has_explicit_predicates())
    }

    pub(crate) fn probe_query(&self, target_id: Option<String>) -> PageProbeQuery {
        PageProbeQuery {
            target_id,
            tab_index: self.tab_index,
            text_appears_lower: self
                .text_appears
                .as_deref()
                .map(str::to_ascii_lowercase),
            text_gone_lower: self
                .text_gone
                .as_deref()
                .map(str::to_ascii_lowercase),
            include_content_hash: self.watch_dom_change(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Baseline {
    pub(crate) target_id: String,
    pub(crate) url: String,
    pub(crate) title: String,
    pub(crate) time_origin: Option<String>,
    pub(crate) content_hash: Option<String>,
    pub(crate) iframe_sig: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct WatchArmed {
    pub(crate) target_id: String,
    pub(crate) baseline_url: String,
    pub(crate) baseline_title: String,
    pub(crate) timeout_seconds: u64,
    pub(crate) notify_on_timeout: bool,
    pub(crate) on_reload: bool,
    pub(crate) on_dom_change: bool,
    pub(crate) mode: &'static str,
}

/// Active watcher handle stored per bot in `Boxes::page_watches`. Dropping it immediately cancels the task.
pub(crate) struct WatchHandle {
    pub(crate) id: u64,
    pub(crate) armed_since_ms: i64,
    cancel: Option<oneshot::Sender<()>>,
}

impl WatchHandle {
    pub(crate) fn disarm(&mut self) {
        self.cancel.take();
    }
}

impl Drop for WatchHandle {
    fn drop(&mut self) {
        if let Some(tx) = self.cancel.take() {
            let _ = tx.send(());
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum EvalAction {
    Continue,
    Settling(Duration),
    Fire {
        summary: String,
        positive_transition: bool,
    },
}

struct SettlingState {
    first_detected: Instant,
    last_change: Instant,
    stability_key: String,
}

struct MatchSnapshot {
    summary: String,
    stability_key: String,
    still_loading: bool,
    positive_transition: bool,
}

/// Pure, deterministic trigger + debounce evaluator for page changes.
pub(crate) struct WatchEvaluator {
    spec: WatchSpec,
    baseline: Baseline,
    timings: WatchTimings,
    settling: Option<SettlingState>,
}

impl WatchEvaluator {
    pub(crate) fn new(spec: WatchSpec, baseline: Baseline, timings: WatchTimings) -> Self {
        Self {
            spec,
            baseline,
            timings,
            settling: None,
        }
    }

    pub(crate) fn reset_settling(&mut self) {
        self.settling = None;
    }

    pub(crate) fn target_id(&self) -> &str {
        &self.baseline.target_id
    }

    pub(crate) fn spec(&self) -> &WatchSpec {
        &self.spec
    }

    pub(crate) fn evaluate(&mut self, now: Instant, outcome: &PageProbeOutcome) -> EvalAction {
        let Some(matched) = self.check_match(outcome) else {
            self.settling = None;
            return EvalAction::Continue;
        };

        if self.timings.settle_debounce.is_zero() {
            self.settling = None;
            return EvalAction::Fire {
                summary: matched.summary,
                positive_transition: matched.positive_transition,
            };
        }

        match &mut self.settling {
            None => {
                self.settling = Some(SettlingState {
                    first_detected: now,
                    last_change: now,
                    stability_key: matched.stability_key,
                });
                EvalAction::Settling(self.timings.settle_debounce)
            }
            Some(state) => {
                let total_elapsed = now.saturating_duration_since(state.first_detected);
                if total_elapsed >= self.timings.max_settle_wait {
                    self.settling = None;
                    return EvalAction::Fire {
                        summary: matched.summary,
                        positive_transition: matched.positive_transition,
                    };
                }
                let max_remaining = self.timings.max_settle_wait.saturating_sub(total_elapsed);
                if state.stability_key != matched.stability_key {
                    // Multi-hop redirect or title update mid-settle: wait another debounce window (bounded).
                    state.stability_key = matched.stability_key;
                    state.last_change = now;
                    return EvalAction::Settling(self.timings.settle_debounce.min(max_remaining));
                }
                if matched.still_loading {
                    let wait = (self.timings.settle_debounce / 2)
                        .max(Duration::from_millis(10))
                        .min(max_remaining);
                    return EvalAction::Settling(wait);
                }
                let stable_for = now.saturating_duration_since(state.last_change);
                if stable_for >= self.timings.settle_debounce {
                    self.settling = None;
                    EvalAction::Fire {
                        summary: matched.summary,
                        positive_transition: matched.positive_transition,
                    }
                } else {
                    let remaining = self.timings.settle_debounce.saturating_sub(stable_for);
                    EvalAction::Settling(remaining.min(max_remaining))
                }
            }
        }
    }

    fn reload_changed(&self, tab: &keys::PageTabSnapshot) -> bool {
        match (&self.baseline.time_origin, &tab.time_origin) {
            (Some(base), Some(cur)) => !base.is_empty() && !cur.is_empty() && base != cur,
            _ => false,
        }
    }

    fn content_hash_changed(&self, tab: &keys::PageTabSnapshot) -> bool {
        match (&self.baseline.content_hash, &tab.content_hash) {
            (Some(base), Some(cur)) => !base.is_empty() && !cur.is_empty() && base != cur,
            _ => false,
        }
    }

    fn iframe_sig_changed(&self, tab: &keys::PageTabSnapshot) -> bool {
        match (&self.baseline.iframe_sig, &tab.iframe_sig) {
            (Some(base), Some(cur)) => !base.is_empty() && !cur.is_empty() && base != cur,
            _ => false,
        }
    }

    fn check_match(&self, outcome: &PageProbeOutcome) -> Option<MatchSnapshot> {
        match outcome {
            PageProbeOutcome::TargetClosed => Some(MatchSnapshot {
                summary: "watched tab/popup closed".to_string(),
                stability_key: "<closed>".to_string(),
                still_loading: false,
                positive_transition: false,
            }),
            PageProbeOutcome::Tab(tab) => {
                if is_transient_url(&tab.url) {
                    return None;
                }
                let still_loading =
                    !tab.ready_state.is_empty() && tab.ready_state != "complete";
                let positive_transition = is_http_url(&tab.url);
                let stability_key = format!(
                    "{}|{}|{}|{}|{}",
                    strip_fragment(&tab.url),
                    clean_inline(&tab.title, MAX_TITLE_CHARS),
                    tab.time_origin.as_deref().unwrap_or(""),
                    tab.content_hash.as_deref().unwrap_or(""),
                    tab.iframe_sig.as_deref().unwrap_or(""),
                );
                let safe_url = sanitize_url_for_notice(&tab.url);

                if self.spec.has_explicit_predicates() {
                    let url_lower = tab.url.to_ascii_lowercase();
                    let mut reasons = Vec::new();
                    let mut all_matched = true;

                    if let Some(needle) = &self.spec.url_contains {
                        if !url_lower.contains(&needle.to_ascii_lowercase()) {
                            all_matched = false;
                        } else {
                            reasons.push(format!(
                                "URL matched \"{}\" ({safe_url})",
                                clean_inline(needle, 80)
                            ));
                        }
                    }
                    if all_matched && let Some(needle) = &self.spec.url_not_contains {
                        if url_lower.contains(&needle.to_ascii_lowercase()) {
                            all_matched = false;
                        } else {
                            reasons.push(format!(
                                "URL no longer contains \"{}\" ({safe_url})",
                                clean_inline(needle, 80)
                            ));
                        }
                    }
                    if all_matched && let Some(needle) = &self.spec.text_appears {
                        if tab.text_appears_match != Some(true) {
                            all_matched = false;
                        } else {
                            reasons.push(format!(
                                "page text appeared: \"{}\" on {safe_url}",
                                clean_inline(needle, 80)
                            ));
                        }
                    }
                    if all_matched && let Some(needle) = &self.spec.text_gone {
                        if tab.text_gone_present != Some(false) {
                            all_matched = false;
                        } else {
                            reasons.push(format!(
                                "page text disappeared: \"{}\" on {safe_url}",
                                clean_inline(needle, 80)
                            ));
                        }
                    }
                    if all_matched {
                        return Some(MatchSnapshot {
                            summary: reasons.join("; "),
                            stability_key,
                            still_loading,
                            positive_transition,
                        });
                    }
                    if self.spec.watch_reload() && self.reload_changed(tab) {
                        return Some(MatchSnapshot {
                            summary: format!("page reloaded on {safe_url}"),
                            stability_key,
                            still_loading,
                            positive_transition,
                        });
                    }
                    if self.spec.watch_dom_change() && !still_loading {
                        if self.iframe_sig_changed(tab) {
                            return Some(MatchSnapshot {
                                summary: format!("embedded verification frame changed on {safe_url}"),
                                stability_key,
                                still_loading: false,
                                positive_transition,
                            });
                        }
                        if self.content_hash_changed(tab) {
                            return Some(MatchSnapshot {
                                summary: format!("page content changed on {safe_url}"),
                                stability_key,
                                still_loading: false,
                                positive_transition,
                            });
                        }
                    }
                    return None;
                }

                // Default mode: wake on URL change (origin/path/query, ignoring fragment),
                // settled title change, full-page reload (when `watch_reload()` is true),
                // or settled iframe/SPA content-hash change (when `watch_dom_change()` is true).
                if strip_fragment(&tab.url) != strip_fragment(&self.baseline.url) {
                    let old_safe = sanitize_url_for_notice(&self.baseline.url);
                    let summary = if old_safe == safe_url {
                        format!("URL updated on {safe_url}")
                    } else {
                        format!("URL changed from {old_safe} to {safe_url}")
                    };
                    return Some(MatchSnapshot {
                        summary,
                        stability_key,
                        still_loading,
                        positive_transition,
                    });
                }

                let cur_title = clean_inline(&tab.title, MAX_TITLE_CHARS);
                let base_title = clean_inline(&self.baseline.title, MAX_TITLE_CHARS);
                if !cur_title.is_empty() && cur_title != base_title && !still_loading {
                    let summary = if base_title.is_empty() {
                        format!("page title changed to \"{cur_title}\" on {safe_url}")
                    } else {
                        format!(
                            "page title changed from \"{base_title}\" to \"{cur_title}\" on {safe_url}"
                        )
                    };
                    return Some(MatchSnapshot {
                        summary,
                        stability_key,
                        still_loading: false,
                        positive_transition,
                    });
                }

                if self.spec.watch_reload() && self.reload_changed(tab) {
                    return Some(MatchSnapshot {
                        summary: format!("page reloaded on {safe_url}"),
                        stability_key,
                        still_loading,
                        positive_transition,
                    });
                }

                if self.spec.watch_dom_change() && !still_loading {
                    if self.iframe_sig_changed(tab) {
                        return Some(MatchSnapshot {
                            summary: format!("embedded verification frame changed on {safe_url}"),
                            stability_key,
                            still_loading: false,
                            positive_transition,
                        });
                    }
                    if self.content_hash_changed(tab) {
                        return Some(MatchSnapshot {
                            summary: format!("page content changed on {safe_url}"),
                            stability_key,
                            still_loading: false,
                            positive_transition,
                        });
                    }
                }

                None
            }
        }
    }
}

pub(crate) fn is_transient_url(url: &str) -> bool {
    let trimmed = url.trim();
    trimmed.is_empty() || trimmed.eq_ignore_ascii_case("about:blank")
}

pub(crate) fn is_http_url(url: &str) -> bool {
    let trimmed = url.trim();
    trimmed
        .get(..7)
        .is_some_and(|p| p.eq_ignore_ascii_case("http://"))
        || trimmed
            .get(..8)
            .is_some_and(|p| p.eq_ignore_ascii_case("https://"))
}

/// Strips URL `#fragment` while preserving scheme, host, path, and query for change comparison.
pub(crate) fn strip_fragment(url: &str) -> String {
    if let Ok(mut parsed) = reqwest::Url::parse(url) {
        parsed.set_fragment(None);
        return parsed.to_string();
    }
    url.split('#').next().unwrap_or(url).to_string()
}

fn looks_like_secret_segment(segment: &str) -> bool {
    // JWTs (`header.payload.signature`)
    if segment.starts_with("eyJ") && segment.matches('.').count() >= 2 && segment.len() >= 24 {
        return true;
    }
    // Long hex token (>= 32 hex chars)
    if segment.len() >= 32 && segment.bytes().all(|b| b.is_ascii_hexdigit()) {
        return true;
    }
    // Long opaque base64url/alphanumeric token (>= 40 chars containing both letters and digits)
    if segment.len() >= 40
        && segment
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'=' | b'.'))
        && segment.bytes().any(|b| b.is_ascii_alphabetic())
        && segment.bytes().any(|b| b.is_ascii_digit())
    {
        return true;
    }
    false
}

/// Sanitizes a URL for inclusion in chat/wake notices:
/// - Strips userinfo, query strings, and fragments (where OAuth codes, magic-link tokens, and session IDs live).
/// - Redacts path segments that look like JWTs or long opaque tokens.
/// - Preserves scheme + host + readable path.
pub(crate) fn sanitize_url_for_notice(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "(blank)".to_string();
    }
    if let Ok(mut parsed) = reqwest::Url::parse(trimmed) {
        let _ = parsed.set_username("");
        let _ = parsed.set_password(None);
        parsed.set_query(None);
        parsed.set_fragment(None);
        if let Some(segments) = parsed.path_segments() {
            let rewritten: Vec<String> = segments
                .map(|seg| {
                    if looks_like_secret_segment(seg) {
                        "[redacted]".to_string()
                    } else {
                        seg.to_string()
                    }
                })
                .collect();
            let had_leading_slash = parsed.path().starts_with('/');
            let new_path = if had_leading_slash {
                format!("/{}", rewritten.join("/"))
            } else {
                rewritten.join("/")
            };
            parsed.set_path(&new_path);
        }
        return clean_inline(parsed.as_str(), MAX_URL_FALLBACK_CHARS);
    }
    let no_query = trimmed.split(['?', '#']).next().unwrap_or(trimmed);
    clean_inline(no_query, MAX_URL_FALLBACK_CHARS)
}

pub(crate) fn clean_inline(raw: &str, max_chars: usize) -> String {
    let mut out = String::new();
    let mut last_space = true;
    for ch in raw.chars() {
        let normalized = if ch.is_control() || ch.is_whitespace() {
            ' '
        } else {
            ch
        };
        if normalized == ' ' {
            if !last_space {
                out.push(' ');
                last_space = true;
            }
        } else {
            out.push(normalized);
            last_space = false;
        }
        if out.chars().count() >= max_chars {
            break;
        }
    }
    out.trim().to_string()
}

/// Runs `text` through `secrets::redact` (imported passwords + WebAuthn/TOTP secrets)
/// AND `crate::secret_mask::mask` (secret-shaped tokens/keys/JWTs).
/// Fails closed to `fallback` if redaction cannot inspect the string.
pub(crate) fn redact_notice_text(
    data: &Path,
    bot: &str,
    text: String,
    fallback: &str,
) -> String {
    let text = super::card_guard::mask_text(data, bot, &text);
    let mut redact_secrets = secrets::load(data, bot);
    redact_secrets.extend(keys::sensitive_strings(data, bot));
    let redacted = if redact_secrets.is_empty() {
        text
    } else {
        let Ok(bytes) = serde_json::to_vec(&serde_json::Value::String(text.clone())) else {
            return crate::secret_mask::mask(fallback);
        };
        match secrets::redact(&bytes, &redact_secrets) {
            secrets::Redacted::Clean => text,
            secrets::Redacted::Masked(masked) => {
                serde_json::from_slice::<String>(&masked).unwrap_or_else(|_| fallback.to_string())
            }
            secrets::Redacted::Unreadable => fallback.to_string(),
        }
    };
    crate::secret_mask::mask(&redacted)
}

pub(crate) fn format_wake_notice(
    data: &Path,
    bot: &str,
    trigger: &str,
    reason: Option<&str>,
    hold_released: bool,
) -> String {
    let mut text = if hold_released {
        format!(
            "[From SwarmHub] Browser Box page change detected: {trigger}. The waiting-for-person hold has been released."
        )
    } else {
        format!("[From SwarmHub] Browser Box page change detected: {trigger}.")
    };
    if let Some(reason) = reason.map(|r| clean_inline(r, MAX_REASON_CHARS)).filter(|r| !r.is_empty()) {
        text.push_str(" Reason: ");
        text.push_str(&reason);
        if !reason.ends_with(['.', '!', '?']) {
            text.push('.');
        }
    }
    let fallback = if hold_released {
        text.push_str(" Immediately inspect the page with browser_snapshot and continue your task without waiting for the person to reply.");
        SAFE_FALLBACK_WAKE_RELEASED
    } else {
        text.push_str(" The waiting-for-person hold (if active) was NOT released; inspect read-only with browser_tabs(action=\"list\") or browser_snapshot, or wait for the person's reply or handback.");
        SAFE_FALLBACK_WAKE_HELD
    };
    redact_notice_text(data, bot, text, fallback)
}

pub(crate) fn format_timeout_notice(
    data: &Path,
    bot: &str,
    timeout_secs: u64,
    reason: Option<&str>,
) -> String {
    let mut text = format!(
        "[From SwarmHub] Browser Box page watch timed out after {timeout_secs}s without detecting the expected change."
    );
    if let Some(reason) = reason.map(|r| clean_inline(r, MAX_REASON_CHARS)).filter(|r| !r.is_empty()) {
        text.push_str(" Reason: ");
        text.push_str(&reason);
        if !reason.ends_with(['.', '!', '?']) {
            text.push('.');
        }
    }
    text.push_str(" Check in with the person or inspect the page (browser_snapshot) before proceeding.");
    redact_notice_text(data, bot, text, SAFE_FALLBACK_TIMEOUT)
}

/// Spawns the on-demand page watcher task for `bot`. Returns a `WatchHandle` whose `Drop` cancels it.
#[allow(clippy::too_many_arguments)]
pub(crate) fn spawn_watch(
    boxes: Arc<Boxes>,
    data: PathBuf,
    bot: String,
    watch_id: u64,
    armed_handback_seq: u64,
    armed_since_ms: i64,
    evaluator: WatchEvaluator,
    timings: WatchTimings,
) -> WatchHandle {
    let (cancel_tx, mut cancel_rx) = oneshot::channel::<()>();
    let screen_key = crate::desktop::Screen::Box { bot: bot.clone() }.key();
    let timeout_dur = evaluator.spec().timeout;
    let deadline = Instant::now() + timeout_dur;

    tokio::spawn(async move {
        let mut evaluator = evaluator;
        let mut take_overs = crate::desktop::take_overs();
        let mut next_wait = timings.poll_interval;

        loop {
            let now = Instant::now();
            if now >= deadline {
                let still_mine = boxes.take_page_watch_if(&bot, watch_id);
                if still_mine
                    && evaluator.spec().notify_on_timeout
                    && !crate::desktop::controlled(&screen_key)
                    && crate::desktop::handback_seq(&screen_key) == armed_handback_seq
                    && !boxes.asked(&bot, armed_since_ms).1
                {
                    let notice = format_timeout_notice(
                        &data,
                        &bot,
                        timeout_dur.as_secs(),
                        evaluator.spec().reason.as_deref(),
                    );
                    boxes.notify_holder_async(&bot, notice).await;
                }
                return;
            }

            let sleep_target = (now + next_wait).min(deadline);
            tokio::select! {
                biased;
                _ = &mut cancel_rx => return,
                Ok(()) = take_overs.changed() => {
                    if crate::desktop::controlled(&screen_key) {
                        evaluator.reset_settling();
                    }
                    if crate::desktop::handback_seq(&screen_key) > armed_handback_seq {
                        boxes.take_page_watch_if(&bot, watch_id);
                        return;
                    }
                    next_wait = timings.poll_interval;
                    continue;
                }
                _ = tokio::time::sleep_until(sleep_target) => {}
            }

            if Instant::now() >= deadline {
                // Loop back to handle deadline cleanly in one place.
                next_wait = Duration::ZERO;
                continue;
            }

            // If the person completed a manual Take Control -> Hand Back, or replied directly in chat,
            // cancel silently (manual Hand Back / chat reply already wakes the bot).
            if crate::desktop::handback_seq(&screen_key) > armed_handback_seq
                || boxes.asked(&bot, armed_since_ms).1
            {
                boxes.take_page_watch_if(&bot, watch_id);
                return;
            }

            // Critical safety rule: while the person holds manual Take Control, NEVER probe or wake.
            if crate::desktop::controlled(&screen_key) {
                evaluator.reset_settling();
                next_wait = timings.poll_interval;
                continue;
            }

            let query = evaluator
                .spec()
                .probe_query(Some(evaluator.target_id().to_string()));
            let probe_result = tokio::select! {
                biased;
                _ = &mut cancel_rx => return,
                res = boxes.probe_page(&bot, query) => res,
            };

            // Re-check manual control / handback / human reply after awaiting CDP probe to prevent races.
            if crate::desktop::handback_seq(&screen_key) > armed_handback_seq
                || boxes.asked(&bot, armed_since_ms).1
            {
                boxes.take_page_watch_if(&bot, watch_id);
                return;
            }
            if crate::desktop::controlled(&screen_key) {
                evaluator.reset_settling();
                next_wait = timings.poll_interval;
                continue;
            }

            let outcome = match probe_result {
                Ok(outcome) => outcome,
                Err(_) => {
                    // Transient navigation/CDP hiccup: wait and retry until timeout or cancel.
                    next_wait = timings.poll_interval;
                    continue;
                }
            };

            match evaluator.evaluate(Instant::now(), &outcome) {
                EvalAction::Continue => {
                    next_wait = timings.poll_interval;
                }
                EvalAction::Settling(wait) => {
                    next_wait = wait;
                }
                EvalAction::Fire {
                    summary: trigger,
                    positive_transition,
                } => {
                    // Strictly one-shot: claim removal atomically; if cancelled/replaced concurrently, abort.
                    if !boxes.take_page_watch_if(&bot, watch_id) {
                        return;
                    }
                    // Final safety check before releasing scoped hold or waking bot.
                    if crate::desktop::controlled(&screen_key)
                        || crate::desktop::handback_seq(&screen_key) > armed_handback_seq
                        || boxes.asked(&bot, armed_since_ms).1
                    {
                        return;
                    }
                    // Release scoped WaitingForPerson hold ONLY on a positive settled non-blank http(s)
                    // page transition — NEVER on TargetClosed, Chrome crash, about:blank, or Take Control.
                    let hold_released = if positive_transition
                        && let Some(wait) = evaluator.spec().clear_waiting.as_ref()
                    {
                        boxes
                            .clear_waiting_for_person_if(&data, &bot, wait)
                            .await
                            .unwrap_or(false)
                    } else {
                        false
                    };
                    // Re-check after awaiting lock in case Take Control, handback, or human reply raced in.
                    if crate::desktop::controlled(&screen_key)
                        || crate::desktop::handback_seq(&screen_key) > armed_handback_seq
                        || boxes.asked(&bot, armed_since_ms).1
                    {
                        return;
                    }
                    let notice = format_wake_notice(
                        &data,
                        &bot,
                        &trigger,
                        evaluator.spec().reason.as_deref(),
                        hold_released,
                    );
                    boxes.notify_holder_async(&bot, notice).await;
                    return;
                }
            }
        }
    });

    WatchHandle {
        id: watch_id,
        armed_since_ms,
        cancel: Some(cancel_tx),
    }
}

#[cfg(test)]
#[path = "watch_tests.rs"]
mod tests;
