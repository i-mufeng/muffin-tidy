//! V4 adds isolated review state. Never change v2/v3 manifest column order.
pub(super) const SCHEMA: &str = r#"
CREATE TABLE ai_policy(
 singleton INTEGER PRIMARY KEY CHECK(singleton=1),
 review_generation INTEGER NOT NULL DEFAULT 0 CHECK(review_generation>=0),
 rank_generation INTEGER NOT NULL DEFAULT 0 CHECK(rank_generation>=0),
 paused_reason TEXT, cloud_enabled INTEGER NOT NULL DEFAULT 0 CHECK(cloud_enabled IN (0,1)),
 account_binding TEXT, budget_micros INTEGER NOT NULL DEFAULT 0 CHECK(budget_micros>=0)
) STRICT;
INSERT INTO ai_policy(singleton) VALUES(1);
CREATE TABLE ai_clear_history(
 singleton INTEGER PRIMARY KEY CHECK(singleton=1),
 clear_generation INTEGER NOT NULL DEFAULT 0 CHECK(clear_generation>=0),
 exposure_seq INTEGER NOT NULL DEFAULT 0 CHECK(exposure_seq>=0),
 charge_seq INTEGER NOT NULL DEFAULT 0 CHECK(charge_seq>=0)
) STRICT;
CREATE TABLE ai_exclusions(
 content_digest TEXT NOT NULL, asset_id TEXT NOT NULL, asset_rev INTEGER NOT NULL,
 PRIMARY KEY(content_digest,asset_id,asset_rev),
 FOREIGN KEY(asset_id,asset_rev) REFERENCES asset_versions(asset_id,asset_rev)
) STRICT;
CREATE INDEX ai_exclusion_lineage ON ai_exclusions(asset_id,asset_rev);
CREATE TABLE ai_plans(
 plan_id TEXT PRIMARY KEY, instance_epoch TEXT NOT NULL, plan_digest TEXT NOT NULL,
 session_digest TEXT NOT NULL, review_generation INTEGER NOT NULL,
 state TEXT NOT NULL, state_version INTEGER NOT NULL CHECK(state_version>=0),
 expires_at INTEGER NOT NULL, revoked_at INTEGER, reason_code TEXT
) STRICT;
CREATE TABLE ai_requests(
 request_id TEXT PRIMARY KEY, plan_id TEXT NOT NULL REFERENCES ai_plans,
 request_no INTEGER NOT NULL CHECK(request_no>=0),
 intent_key TEXT NOT NULL, expected_version INTEGER NOT NULL CHECK(expected_version>=0),
 mode TEXT NOT NULL CHECK(mode IN ('local_only','cache_only','send')),
 state TEXT NOT NULL, reason_code TEXT,
 CHECK(state NOT IN ('reserved','sending') OR mode='send'), UNIQUE(plan_id,request_no)
) STRICT;
CREATE UNIQUE INDEX ai_inflight ON ai_requests(intent_key) WHERE state IN ('reserved','sending');
CREATE TRIGGER ai_mode_guard BEFORE UPDATE OF mode ON ai_requests
 WHEN (OLD.mode='local_only' AND NEW.mode!='local_only') OR (OLD.mode='cache_only' AND NEW.mode='send')
 BEGIN SELECT RAISE(ABORT,'review mode cannot widen'); END;
-- A restored ledger must stand alone after all plans and send permissions are discarded.
CREATE TABLE ai_charges(
 attempt_id TEXT PRIMARY KEY, plan_id TEXT NOT NULL, request_no INTEGER NOT NULL CHECK(request_no>=0),
 intent_key TEXT NOT NULL, budget_day TEXT NOT NULL,
 reserved_micros INTEGER NOT NULL CHECK(reserved_micros>=0),
 settled_micros INTEGER CHECK(settled_micros>=0), price_rev TEXT NOT NULL,
 prompt_tokens INTEGER CHECK(prompt_tokens>=0), completion_tokens INTEGER CHECK(completion_tokens>=0),
 charge_seq INTEGER NOT NULL UNIQUE CHECK(charge_seq>0),
 state TEXT NOT NULL CHECK(state IN ('reserved','dispatching','released','unknown','settled')),
 CHECK((state='settled')=(settled_micros IS NOT NULL)), UNIQUE(plan_id,request_no)
) STRICT;
CREATE UNIQUE INDEX ai_unresolved ON ai_charges(intent_key) WHERE state IN ('reserved','dispatching','unknown');
CREATE INDEX ai_spend ON ai_charges(budget_day,state);
CREATE TABLE ai_model_runs(
 model_key TEXT PRIMARY KEY, contract_rev TEXT NOT NULL,
 dataset_digest TEXT NOT NULL, report_digest TEXT NOT NULL,
 active INTEGER NOT NULL DEFAULT 0 CHECK(active IN (0,1)), revocation_reason TEXT
) STRICT;
CREATE UNIQUE INDEX ai_active_model ON ai_model_runs(active) WHERE active=1;
CREATE TABLE ai_history(
 report_id TEXT PRIMARY KEY, protocol TEXT NOT NULL, summary TEXT NOT NULL CHECK(json_valid(summary))
) STRICT;
"#;

// Nonportable controls and cache receipts. Added idempotently on opening
// pre-P10 v4 libraries without changing any manifest column or user_version.
pub(super) const LOCAL: &str = r#"
CREATE TABLE IF NOT EXISTS preference_artifacts(
 model_key TEXT PRIMARY KEY REFERENCES ai_model_runs(model_key) ON DELETE CASCADE,
 payload BLOB NOT NULL
) STRICT;
CREATE TABLE IF NOT EXISTS review_runtime(
 singleton INTEGER PRIMARY KEY CHECK(singleton=1),
 batch_limit INTEGER NOT NULL DEFAULT 0, count_limit INTEGER NOT NULL DEFAULT 0,
 cache_generation INTEGER NOT NULL DEFAULT 0, last_clock INTEGER NOT NULL DEFAULT 0,
 price_rev TEXT NOT NULL DEFAULT ''
) STRICT;
INSERT OR IGNORE INTO review_runtime(singleton) VALUES(1);
CREATE TABLE IF NOT EXISTS review_cleanup(binding TEXT PRIMARY KEY) STRICT;
CREATE TABLE IF NOT EXISTS review_retired(binding_digest TEXT PRIMARY KEY) STRICT;
CREATE TABLE IF NOT EXISTS review_pilot(
 singleton INTEGER PRIMARY KEY CHECK(singleton=1),
 account TEXT NOT NULL, payload_digest TEXT NOT NULL
) STRICT;
CREATE TABLE IF NOT EXISTS review_acceptance(
 set_key TEXT PRIMARY KEY, request_key TEXT NOT NULL, payload_digest TEXT NOT NULL,
 cache_generation INTEGER NOT NULL, accepted_at INTEGER NOT NULL
) STRICT;
CREATE INDEX IF NOT EXISTS review_expire ON review_acceptance(accepted_at);
-- Keep pre-P11 v4 tables readable without adding a column to historical
-- receipts. A legacy receipt without this binding cannot authorize a hit.
CREATE TABLE IF NOT EXISTS review_view_scope(
 set_key TEXT PRIMARY KEY REFERENCES review_acceptance(set_key) ON DELETE CASCADE,
 scope_digest TEXT NOT NULL
) STRICT;
"#;
