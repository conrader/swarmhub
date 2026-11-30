BEGIN IMMEDIATE;
-- Phase 3: Unified zero-token trigger engine, event deduplication, standing remediation policies, and circuit breakers.
CREATE TABLE triggers (
  id INTEGER PRIMARY KEY,
  name TEXT NOT NULL,
  owner_bot TEXT NOT NULL,
  source_kind TEXT NOT NULL CHECK(source_kind IN ('github','health_probe','routine_escalation','webhook')),
  config_json TEXT NOT NULL,
  remediation_scope TEXT NOT NULL DEFAULT 'investigate_only'
    CHECK(remediation_scope IN ('investigate_only','draft_pr_or_brief','auto_remediate_with_review')),
  enabled INTEGER NOT NULL DEFAULT 1,
  poll_interval_secs INTEGER NOT NULL DEFAULT 60 CHECK(poll_interval_secs >= 10 AND poll_interval_secs <= 86400),
  cooldown_secs INTEGER NOT NULL DEFAULT 300 CHECK(cooldown_secs >= 0 AND cooldown_secs <= 86400),
  max_consecutive_failures INTEGER NOT NULL DEFAULT 2 CHECK(max_consecutive_failures >= 1 AND max_consecutive_failures <= 10),
  daily_action_cap INTEGER NOT NULL DEFAULT 20 CHECK(daily_action_cap >= 1 AND daily_action_cap <= 500),
  consecutive_failures INTEGER NOT NULL DEFAULT 0,
  circuit_open INTEGER NOT NULL DEFAULT 0,
  circuit_reason TEXT NOT NULL DEFAULT '',
  etag TEXT,
  last_checked_ms INTEGER,
  next_check_ms INTEGER NOT NULL DEFAULT 0,
  last_fired_ms INTEGER,
  webhook_secret_hash TEXT,
  created_ms INTEGER NOT NULL,
  updated_ms INTEGER NOT NULL
);
CREATE INDEX triggers_due ON triggers(enabled, circuit_open, next_check_ms);
CREATE INDEX triggers_by_owner ON triggers(owner_bot, id);

CREATE TABLE trigger_events (
  id INTEGER PRIMARY KEY,
  trigger_id INTEGER NOT NULL REFERENCES triggers(id) ON DELETE CASCADE,
  dedupe_key TEXT NOT NULL,
  severity TEXT NOT NULL DEFAULT 'normal' CHECK(severity IN ('clean','normal','urgent')),
  summary TEXT NOT NULL,
  payload_json TEXT NOT NULL DEFAULT '{}',
  state TEXT NOT NULL DEFAULT 'dispatched'
    CHECK(state IN ('dispatched','remediated','failed','escalated','suppressed')),
  goal_id INTEGER,
  outcome_summary TEXT NOT NULL DEFAULT '',
  created_ms INTEGER NOT NULL,
  updated_ms INTEGER NOT NULL
);
CREATE INDEX trigger_events_dedupe ON trigger_events(trigger_id, dedupe_key, created_ms);
CREATE INDEX trigger_events_by_trigger ON trigger_events(trigger_id, id);

PRAGMA user_version=93;
COMMIT;
