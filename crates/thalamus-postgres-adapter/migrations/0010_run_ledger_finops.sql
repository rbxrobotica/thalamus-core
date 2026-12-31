-- 0010_run_ledger_finops.sql
-- Canonical FinOps vocabulary (rbx-governance ADR-0031) on the existing
-- per-run ledger projection. Legacy cost_micros/cost_basis/cost_currency stay
-- in place for existing consumers, and the same values are exposed under the
-- explicit monitored_cost_* names. They are computed from observed usage and
-- the configured price book (subscription records a documented zero marginal
-- rate; unpriced/unknown remains NULL). Billed and reconciled amounts require
-- external billing evidence and stay NULL until an authorized reconciliation
-- integration writes them; absence is explicit, never fabricated as zero.

DROP VIEW IF EXISTS run_ledger;
CREATE VIEW run_ledger AS
SELECT
    r.run_id,
    r.session_id,
    s.principal,
    s.tenant,
    s.product,
    s.workflow,
    s.repository,
    s.branch,
    s.governance_mode,
    r.model_alias,
    r.backend_id,
    r.status,
    r.execution_state,
    COALESCE(
        (r.metadata -> 'usage' ->> 'prompt_tokens')::bigint,
        (r.metadata -> 'partial_usage' ->> 'prompt_tokens')::bigint
    ) AS prompt_tokens,
    COALESCE(
        (r.metadata -> 'usage' ->> 'completion_tokens')::bigint,
        (r.metadata -> 'partial_usage' ->> 'completion_tokens')::bigint
    ) AS completion_tokens,
    COALESCE(
        (r.metadata -> 'usage' ->> 'total_tokens')::bigint,
        (r.metadata -> 'partial_usage' ->> 'total_tokens')::bigint
    ) AS total_tokens,
    (r.metadata ->> 'latency_ms')::bigint AS latency_ms,
    (r.metadata ->> 'cost_micros')::bigint AS cost_micros,
    r.metadata ->> 'cost_basis' AS cost_basis,
    r.metadata ->> 'cost_currency' AS cost_currency,
    (r.metadata ->> 'cost_micros')::bigint AS monitored_cost_micros,
    r.metadata ->> 'cost_basis' AS monitored_cost_basis,
    r.metadata ->> 'cost_currency' AS monitored_cost_currency,
    NULL::bigint AS billed_cost_micros,
    NULL::text AS billed_cost_currency,
    NULL::bigint AS reconciled_cost_micros,
    NULL::text AS reconciliation_status,
    'run_metadata_v1'::text AS cost_projection_version,
    r.metadata ->> 'outcome_unknown' AS outcome_unknown,
    r.metadata ->> 'backend_error' AS backend_error,
    r.metadata ->> 'post_call_status' AS post_call_status,
    r.metadata ->> 'audit_id' AS audit_id,
    r.started_at,
    r.execution_claimed_at,
    r.finished_at,
    EXTRACT(EPOCH FROM (r.finished_at - r.started_at)) * 1000 AS wall_ms
FROM runs r
JOIN sessions s USING (session_id);

COMMENT ON VIEW run_ledger IS
    'Per-run audit and FinOps projection. monitored_cost_* is usage times the versioned price book (subscription = documented zero marginal rate; unpriced/unknown = NULL). billed_cost_* and reconciled_cost_* require external billing evidence and remain NULL until reconciled. principal is attested; repository/branch are client-declared.';

DO $do$
BEGIN
    IF EXISTS (SELECT FROM pg_catalog.pg_roles WHERE rolname = 'thalamus_app') THEN
        EXECUTE 'GRANT SELECT ON run_ledger TO thalamus_app';
    END IF;
END
$do$;
