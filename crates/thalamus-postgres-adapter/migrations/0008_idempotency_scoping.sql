-- 0008_idempotency_scoping.sql
-- Scope lifecycle idempotency keys to their owning governance boundary.
--
-- Before this migration POST /rbx/v1/sessions and POST .../runs matched an
-- idempotency key globally: a key reused by another tenant, client app or
-- session returned the first caller's session/run. Session keys are now
-- scoped by (tenant, source_system, idempotency_key), where source_system is
-- the verified client_app_id; run keys are scoped by
-- (session_id, idempotency_key). The request fingerprint lets an identical
-- retry replay while a different request under the same key is refused as a
-- conflict (matching tool-decision/approval idempotency semantics).
--
-- Existing sessions get source_system = '' (unknown legacy client) so their
-- old keys remain replayable within the same tenant; new requests with an
-- idempotency key require a verified client_app_id upstream.

-- The pre-0008 global unique index (0002) guaranteed that legacy
-- idempotency_key values are globally unique, so backfilling every legacy row
-- with source_system = '' cannot violate the new scoped unique index below.
ALTER TABLE sessions ADD COLUMN IF NOT EXISTS source_system text NOT NULL DEFAULT '';
ALTER TABLE sessions ADD COLUMN IF NOT EXISTS idempotency_fingerprint text;
ALTER TABLE runs ADD COLUMN IF NOT EXISTS idempotency_fingerprint text;

DROP INDEX IF EXISTS sessions_idempotency_key_idx;
CREATE UNIQUE INDEX IF NOT EXISTS sessions_idempotency_scoped_idx
    ON sessions (tenant, source_system, idempotency_key)
    WHERE idempotency_key IS NOT NULL;

DROP INDEX IF EXISTS runs_idempotency_key_idx;
CREATE UNIQUE INDEX IF NOT EXISTS runs_session_idempotency_idx
    ON runs (session_id, idempotency_key)
    WHERE idempotency_key IS NOT NULL;
