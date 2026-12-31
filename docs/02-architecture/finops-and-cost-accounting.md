# FinOps, cost measures and runtime recovery

Canonical vocabulary comes from
[`rbx-governance` ADR-0031](https://github.com/rbxrobotica/rbx-governance/blob/main/docs/adr/ADR-0031-ai-finops-and-inference-resilience.md).
This note records how the current `thalamus-core` implementation maps to it
and which measures remain deliberately absent.

## Vocabulary mapping (v1)

| ADR-0031 term | Current Thalamus v1 representation |
|---|---|
| `budget_limit` / `budget_reservation` / `budget_available` | **Not yet implemented in monetary units.** The existing `budgets` table and `GET /rbx/v1/sessions/{id}/limits` enforce **token allowances** (`max_tokens` / `consumed_tokens`), i.e. a quota, not an authorized monetary `budget_limit`. Do not label token allowances as monetary budget in dashboards. |
| `budget_reservation` (exposure) | Desktop gateways keep conservative pending exposure in `request_attempts.reserved_micros` (`reserved` / `unknown` states) on the affinity ledger. `thalamus-server` itself does not yet reserve monetary exposure before dispatch. |
| `observed_usage` | Run `metadata.usage` / `metadata.partial_usage` (prompt/completion/total tokens) from `BackendPort` usage; `run_ledger.prompt_tokens` / `completion_tokens` / `total_tokens`. |
| `estimated_cost` | Reserved conservative ceiling in desktop gateway attempts (`estimate_exposure`) before dispatch. |
| `monitored_cost` | `run_ledger.monitored_cost_micros` / `monitored_cost_basis` / `monitored_cost_currency`, computed from observed usage and the versioned price book (`THALAMUS_MODEL_PRICES`). `subscription` records an explicit verified zero marginal cost; `unpriced` and missing usage remain `NULL` with the basis preserved. Legacy `cost_micros`/`cost_basis`/`cost_currency` columns remain as compatibility aliases of the same monitored measure. |
| `billed_cost` | `run_ledger.billed_cost_micros` / `billed_cost_currency` — currently `NULL`; requires an authorized provider billing integration. Never inferred from proxy telemetry. |
| `reconciled_cost` | `run_ledger.reconciled_cost_micros` / `reconciliation_status` — currently `NULL`; requires matched billing evidence and provenance. |
| `paid_amount` | Not modeled in Thalamus; belongs to `rbx-ledger` and financial records. |

`run_ledger.cost_projection_version = 'run_metadata_v1'` records the provenance
shape used by the projection. `run_ledger.outcome_unknown` and `backend_error`
expose indeterminate/interrupted runs; they are never reported as successful or
zero cost unless the price book explicitly records a zero marginal rate.

## Metrics supported by the projection

`run_ledger` carries `run_id`, `session_id`, `principal`, `tenant`, `product`,
`workflow`, `repository`, `branch`, `model_alias`, usage, latency, monitored
cost and outcome, so cost can be grouped by model, user, tenant, session or
individual inference. Callers must show coverage/unknown counts alongside any
aggregate; do not sum monitored, billed and reconciled columns as if they were
separate charges.

## Crash recovery and indeterminate executions

A governed call atomically claims a run (`execution_state = 'executing'`,
`execution_claimed_at`). While the backend is in flight (including streaming
calls), the server renews `execution_claimed_at` as a lease heartbeat every
`THALAMUS_RUN_HEARTBEAT_SECONDS` (default 60 s, clamped to at most half of the
stale window). A live execution is therefore not swept just because it exceeds
15 minutes; only a process that stops renewing becomes recoverable. The
provider/policy `max_latency_ms` remains the execution deadline enforced by the
backend adapter; heartbeat renewal stops after that deadline plus a 300 s
unwind grace (unless `max_latency_ms` is zero), so a hanging backend cannot
renew a lease forever. If finalization loses the fence to a prior
`outcome_unknown` recovery, the call returns HTTP 409 `run_outcome_unknown`
(or a terminal stream error event) instead of success, and no completed usage
is recorded against the run. If the server crashes before finalize, the run is
never automatically re-executed. Startup recovery (and lazy recovery on retry,
plus the `thalamus-maintenance` CronJob in `rbx-infra`, which runs daily)
marks leases older than
`THALAMUS_STALE_RUN_SECONDS` (default 900 s) as terminal
`execution_state = 'outcome_unknown'`, `status = 'failed'`, metadata
`backend_error = 'execution_interrupted'`, `outcome_unknown = true`. A later
call on that run gets HTTP 409 `run_outcome_unknown`; no provider invocation is
made. The run stays unpriced (`monitored_cost_micros = NULL`) until provider
usage/billing evidence is reconciled.

## Known gaps before full ADR-0031 compliance

- Monetary `budget_limit` enforcement and pre-dispatch reservations in
  `thalamus-server` (currently token allowances).
- Provider billing ingestion, exact/allocation reconciliation and residual
  reporting (`billed_cost` / `reconciled_cost` stay `NULL`).
- Cache-discount and retry/fallback attempt-level rollups beyond per-run
  metadata; the desktop gateway ledger has attempt-level reservations and
  monitored cost, but no consolidated billing reconciliation yet.
- Cross-node transactional coordination; see the rbx-infra HA assessment.
- Per-run price-book version/unit-price snapshot: current `run_ledger` records
  the measured cost but not the exact price-book snapshot/version used at
  finalize time; preserve that in run metadata before monetary budgets or
  billing reconciliation are enabled.
