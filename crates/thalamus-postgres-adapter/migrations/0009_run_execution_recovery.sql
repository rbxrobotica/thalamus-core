-- 0009_run_execution_recovery.sql
-- A run bound to a governed call is atomically claimed (`executing`) before
-- the backend is invoked. If the server crashes between claim and finalize,
-- the row previously stayed `executing` forever: neither a retry nor a new
-- execution could distinguish "never called" from "provider outcome unknown".
--
-- `execution_claimed_at` records the claim time and is renewed as a lease
-- heartbeat while a live server executes the run. A controlled recovery marks
-- runs whose heartbeat has been silent longer than the stale window as
-- `outcome_unknown` without ever redispatching an inference that may already
-- have been billed. Rows already `executing` at migration time had no recorded
-- claim time; give them a full grace window from the migration rather than
-- treating old started_at as immediately stale.

ALTER TABLE runs ADD COLUMN IF NOT EXISTS execution_claimed_at timestamptz;

UPDATE runs
SET execution_claimed_at = now()
WHERE execution_state = 'executing' AND execution_claimed_at IS NULL;

CREATE INDEX IF NOT EXISTS runs_executing_claimed_idx
    ON runs (execution_claimed_at)
    WHERE execution_state = 'executing';
