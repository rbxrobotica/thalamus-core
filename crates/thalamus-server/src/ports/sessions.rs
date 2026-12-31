//! Session/run lifecycle store (master plan §3, slice 1). In-memory by
//! default; the durable Postgres store (Phase 2 schema) is authoritative when
//! the `postgres` feature + `THALAMUS_DATABASE_URL` are active.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use time::OffsetDateTime;
use uuid::Uuid;

use thalamus_core::{
    ApprovalFingerprint, BudgetLine, RecordOutcome, RunCreationFingerprint, RunRecord, RunStatus,
    SessionCreationFingerprint, SessionLimits, SessionRecord, SessionStatus,
    ToolDecisionFingerprint,
};

/// Input for session creation (principal/token come from the verified caller,
/// never from the request body).
pub struct NewSession {
    pub tenant: String,
    pub product: String,
    pub workflow: String,
    pub principal: Option<String>,
    pub delegation_token_id: Option<String>,
    /// Validated governance mode (ADR-0403); immutable after creation.
    pub governance_mode: String,
    /// Client-declared attribution: the repo/branch the agent works in.
    /// Unlike `principal`, these are asserted by the caller, not attested
    /// by the credential (migration 0007).
    pub repository: Option<String>,
    pub branch: Option<String>,
    /// Verified caller client_app_id used to scope idempotency keys.
    pub source_system: String,
    pub idempotency_key: Option<String>,
}

/// Why session creation was refused.
#[derive(Debug)]
pub enum CreateSessionError {
    /// A replay of `idempotency_key` whose fingerprint does not match the
    /// original request.
    IdempotencyConflict,
    /// Constructed by the durable store glue only.
    #[cfg_attr(not(feature = "postgres"), allow(dead_code))]
    Store(String),
}

/// Why a run was refused.
#[derive(Debug)]
pub enum CreateRunError {
    UnknownSession,
    SessionClosed,
    IdempotencyConflict,
    BudgetExceeded {
        scope_type: String,
        scope_ref: String,
    },
    /// Constructed by the durable store glue only.
    #[cfg_attr(not(feature = "postgres"), allow(dead_code))]
    Store(String),
}

/// Why an execution claim on a run was refused (1:1 run <-> call invariant,
/// SLICE-T1). Mirrors the durable store's error; the in-memory store applies
/// the same semantics.
#[derive(Debug)]
pub enum ClaimRunError {
    UnknownRun,
    SessionClosed,
    RunNotActive,
    AlreadyExecuted,
    /// A stale in-flight execution was recovered as indeterminate; the same
    /// run must not be executed again.
    OutcomeUnknown,
    BudgetExceeded {
        scope_type: String,
        scope_ref: String,
    },
    Store(String),
}

/// Governed tool-invocation decision (§3 `POST /rbx/v1/tool-decisions`).
pub struct ToolDecision {
    pub session_id: Uuid,
    pub run_id: Option<Uuid>,
    pub tool: String,
    /// `allowed` | `denied` (recorded verbatim as the invocation status).
    pub decision: String,
    pub metadata: serde_json::Value,
    /// The caller's verified `client_app_id`. Only meaningful when
    /// `idempotency_key` is set — it scopes the idempotency key alongside
    /// `tenant` (derived from the session, never the body).
    pub source_system: String,
    pub idempotency_key: Option<String>,
}

/// Approval record (§3 `POST /rbx/v1/approvals`). The approver always comes
/// from the verified credential, never from the request body.
pub struct ApprovalInput {
    pub session_id: Option<Uuid>,
    pub run_id: Option<Uuid>,
    pub subject: String,
    pub approver: String,
    pub decision: String,
    pub reason: Option<String>,
    pub metadata: serde_json::Value,
    /// The caller's verified `client_app_id`. Only meaningful when
    /// `idempotency_key` is set.
    pub source_system: String,
    /// When set, `session_id` must also be set (the caller refuses the
    /// request otherwise) — idempotency needs a session to derive `tenant`.
    pub idempotency_key: Option<String>,
}

/// Why recording a tool decision was refused.
#[derive(Debug)]
pub enum RecordToolDecisionError {
    UnknownSession,
    /// A replay of `idempotency_key` whose fingerprint does not match the
    /// original request.
    IdempotencyConflict,
    Store(String),
}

/// Why recording an approval was refused.
#[derive(Debug)]
pub enum RecordApprovalError {
    /// `idempotency_key` was set but `session_id` is missing or unknown.
    UnknownSession,
    /// A replay of `idempotency_key` whose fingerprint does not match the
    /// original request.
    IdempotencyConflict,
    Store(String),
}

/// Evidence reference (§3 `POST /rbx/v1/evidence`): a pointer + content hash,
/// never the evidence payload itself.
pub struct EvidenceInput {
    pub run_id: Option<Uuid>,
    pub kind: String,
    pub uri: String,
    pub content_hash: String,
}

pub trait SessionStore: Send + Sync {
    /// Create or replay a session; the boolean is `true` only for an
    /// idempotent replay so callers do not emit duplicate lifecycle events.
    fn create_session_outcome(
        &self,
        input: &NewSession,
    ) -> Result<(SessionRecord, bool), CreateSessionError>;
    #[allow(
        dead_code,
        reason = "convenience wrapper for callers that only need the record"
    )]
    fn create_session(&self, input: &NewSession) -> Result<SessionRecord, CreateSessionError> {
        self.create_session_outcome(input).map(|(record, _)| record)
    }
    fn close_session(&self, id: &Uuid) -> Result<Option<SessionRecord>, String>;
    /// Create or replay a run; the boolean is `true` only for a replay.
    fn create_run_outcome(
        &self,
        session_id: &Uuid,
        model_alias: Option<&str>,
        idempotency_key: Option<&str>,
    ) -> Result<(RunRecord, bool), CreateRunError>;
    #[allow(
        dead_code,
        reason = "convenience wrapper for callers that only need the record"
    )]
    fn create_run(
        &self,
        session_id: &Uuid,
        model_alias: Option<&str>,
        idempotency_key: Option<&str>,
    ) -> Result<RunRecord, CreateRunError> {
        self.create_run_outcome(session_id, model_alias, idempotency_key)
            .map(|(record, _)| record)
    }
    fn cancel_run(&self, run_id: &Uuid) -> Result<Option<RunRecord>, String>;
    fn session_limits(&self, id: &Uuid) -> Result<Option<SessionLimits>, String>;
    /// Record a tool decision. Refused with `UnknownSession` when the
    /// session does not exist. When `input.idempotency_key` is set, a
    /// replay with an identical fingerprint returns `RecordOutcome::Replayed`
    /// (no new row, no new lifecycle event); a replay with a different
    /// fingerprint is refused as `IdempotencyConflict`.
    fn record_tool_decision(
        &self,
        input: &ToolDecision,
    ) -> Result<RecordOutcome, RecordToolDecisionError>;
    /// Record an approval. Same idempotent-replay semantics as
    /// `record_tool_decision` when `input.idempotency_key` is set.
    fn record_approval(&self, input: &ApprovalInput) -> Result<RecordOutcome, RecordApprovalError>;
    /// Record an evidence reference. Returns the evidence id.
    fn record_evidence(&self, input: &EvidenceInput) -> Result<Uuid, String>;
    /// Load a run together with its owning session (ownership checks I2/I4).
    fn run_with_session(&self, run_id: &Uuid)
        -> Result<Option<(RunRecord, SessionRecord)>, String>;
    /// Atomically claim a run for execution: only a `pending` claim on an
    /// active run under an open session succeeds; governing budgets are
    /// re-checked at claim time. Returns the claimed run + owning session.
    fn claim_run_execution(
        &self,
        run_id: &Uuid,
    ) -> Result<(RunRecord, SessionRecord), ClaimRunError>;
    /// Finish a claimed execution with a final status
    /// (`completed`/`failed`/`cancelled`) and outcome metadata.
    fn finish_run_execution(
        &self,
        run_id: &Uuid,
        final_status: &str,
        outcome: &serde_json::Value,
    ) -> Result<(), String>;
    /// Recover claims left `executing` longer than `stale_after_seconds` by a
    /// crashed/interrupted server. They become terminal `outcome_unknown` and
    /// are never automatically re-executed (the provider may have billed the
    /// request). Returns the recovered run records.
    fn recover_stale_run_executions(
        &self,
        stale_after_seconds: i64,
    ) -> Result<Vec<RunRecord>, String>;
    /// Scoped recovery used by the lazy retry path: only the target run can
    /// transition, never an unrelated long-running call elsewhere.
    fn recover_stale_run_execution(
        &self,
        run_id: &Uuid,
        stale_after_seconds: i64,
    ) -> Result<Option<RunRecord>, String>;
    /// Heartbeat for a live execution: refresh `execution_claimed_at` only
    /// while the run is still `executing`. Returns `false` if the run is no
    /// longer owned by an active execution (finished/recovered/missing).
    fn renew_run_execution_lease(&self, run_id: &Uuid) -> Result<bool, String>;
    /// Add consumed tokens to every budget governing this session.
    fn record_usage(&self, session_id: &Uuid, tokens: i64) -> Result<(), String>;
}

pub type SharedSessionStore = Arc<dyn SessionStore + Send + Sync>;

// === In-memory implementation (tests / no-postgres builds) ===

#[derive(Default)]
struct MemState {
    sessions: HashMap<Uuid, SessionRecord>,
    runs: HashMap<Uuid, RunRecord>,
    /// (tenant, source_system, idempotency_key) -> (session_id, fingerprint)
    session_idempotency: HashMap<(String, String, String), (Uuid, String)>,
    /// (session_id, idempotency_key) -> (run_id, fingerprint)
    run_idempotency: HashMap<(Uuid, String), (Uuid, String)>,
    budgets: Vec<MemBudget>,
    tool_decisions: Vec<(Uuid, String)>,
    /// (tenant, source_system, idempotency_key) -> (invocation_id, fingerprint)
    tool_decision_idempotency: HashMap<(String, String, String), (Uuid, String)>,
    approvals: Vec<(Uuid, String)>,
    /// (tenant, source_system, idempotency_key) -> (approval_id, fingerprint)
    approval_idempotency: HashMap<(String, String, String), (Uuid, String)>,
    evidence: Vec<(Uuid, String)>,
}

#[derive(Clone)]
struct MemBudget {
    scope_type: String,
    scope_ref: String,
    period: String,
    max_tokens: Option<i64>,
    consumed_tokens: i64,
}

/// Non-durable session store. Same lifecycle semantics as the Postgres store;
/// budgets are seeded via [`InMemorySessionStore::set_budget`] (tests).
#[derive(Default)]
pub struct InMemorySessionStore {
    state: Mutex<MemState>,
}

impl InMemorySessionStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Seed or replace a budget line (scope_type + scope_ref + period).
    #[allow(dead_code, reason = "used by integration tests")]
    pub fn set_budget(
        &self,
        scope_type: &str,
        scope_ref: &str,
        period: &str,
        max_tokens: Option<i64>,
        consumed_tokens: i64,
    ) {
        let mut state = self.state.lock().unwrap();
        state.budgets.retain(|b| {
            !(b.scope_type == scope_type && b.scope_ref == scope_ref && b.period == period)
        });
        state.budgets.push(MemBudget {
            scope_type: scope_type.to_owned(),
            scope_ref: scope_ref.to_owned(),
            period: period.to_owned(),
            max_tokens,
            consumed_tokens,
        });
    }

    fn recover_stale(
        &self,
        only: Option<Uuid>,
        stale_after_seconds: i64,
    ) -> Result<Vec<RunRecord>, String> {
        let stale_after = stale_after_seconds.max(1);
        let cutoff = OffsetDateTime::now_utc() - time::Duration::seconds(stale_after);
        let mut state = self.state.lock().unwrap();
        let ids: Vec<Uuid> = state
            .runs
            .values()
            .filter(|run| {
                only.is_none_or(|id| run.run_id == id)
                    && run.execution_state == thalamus_core::RUN_EXECUTION_EXECUTING
                    && run.execution_claimed_at.unwrap_or(run.started_at) < cutoff
            })
            .map(|run| run.run_id)
            .collect();
        let mut recovered = Vec::new();
        for id in ids {
            if let Some(run) = state.runs.get_mut(&id) {
                run.status = RunStatus::Failed;
                run.execution_state = thalamus_core::RUN_EXECUTION_OUTCOME_UNKNOWN.to_owned();
                run.finished_at = Some(OffsetDateTime::now_utc());
                if let Some(meta) = run.metadata.as_object_mut() {
                    meta.insert(
                        "backend_error".to_owned(),
                        serde_json::json!("execution_interrupted"),
                    );
                    meta.insert("outcome_unknown".to_owned(), serde_json::json!(true));
                }
                recovered.push(run.clone());
            }
        }
        Ok(recovered)
    }
}

fn governing<'a>(
    budgets: &'a [MemBudget],
    session_id: &Uuid,
    tenant: &str,
    product: &str,
) -> Vec<&'a MemBudget> {
    let session_ref = session_id.to_string();
    let product_ref = format!("{tenant}/{product}");
    budgets
        .iter()
        .filter(|b| {
            (b.scope_type == "session" && b.scope_ref == session_ref)
                || (b.scope_type == "product" && b.scope_ref == product_ref)
                || (b.scope_type == "tenant" && b.scope_ref == tenant)
        })
        .collect()
}

impl SessionStore for InMemorySessionStore {
    fn create_session_outcome(
        &self,
        input: &NewSession,
    ) -> Result<(SessionRecord, bool), CreateSessionError> {
        let mut state = self.state.lock().unwrap();
        let fingerprint = input.idempotency_key.as_ref().map(|_| {
            SessionCreationFingerprint::new(
                &input.tenant,
                &input.source_system,
                &input.product,
                &input.workflow,
                input.principal.as_deref(),
                &input.governance_mode,
                input.repository.as_deref(),
                input.branch.as_deref(),
            )
            .hash_hex()
        });
        if let (Some(key), Some(fingerprint)) = (&input.idempotency_key, &fingerprint) {
            let map_key = (
                input.tenant.clone(),
                input.source_system.clone(),
                key.clone(),
            );
            if let Some((existing_id, existing_fingerprint)) =
                state.session_idempotency.get(&map_key)
            {
                if existing_fingerprint != fingerprint {
                    return Err(CreateSessionError::IdempotencyConflict);
                }
                return Ok((state.sessions[existing_id].clone(), true));
            }
        }
        let now = OffsetDateTime::now_utc();
        let record = SessionRecord {
            session_id: Uuid::new_v4(),
            tenant: input.tenant.clone(),
            product: input.product.clone(),
            workflow: input.workflow.clone(),
            principal: input.principal.clone(),
            delegation_token_id: input.delegation_token_id.clone(),
            repository: input.repository.clone(),
            branch: input.branch.clone(),
            status: SessionStatus::Open,
            governance_mode: input.governance_mode.clone(),
            retention_class: "standard".to_owned(),
            created_at: now,
            updated_at: now,
        };
        if let (Some(key), Some(fingerprint)) = (&input.idempotency_key, &fingerprint) {
            let map_key = (
                input.tenant.clone(),
                input.source_system.clone(),
                key.clone(),
            );
            state
                .session_idempotency
                .insert(map_key, (record.session_id, fingerprint.clone()));
        }
        state.sessions.insert(record.session_id, record.clone());
        Ok((record, false))
    }

    fn close_session(&self, id: &Uuid) -> Result<Option<SessionRecord>, String> {
        let mut state = self.state.lock().unwrap();
        Ok(state.sessions.get_mut(id).map(|s| {
            s.status = SessionStatus::Closed;
            s.updated_at = OffsetDateTime::now_utc();
            s.clone()
        }))
    }

    fn create_run_outcome(
        &self,
        session_id: &Uuid,
        model_alias: Option<&str>,
        idempotency_key: Option<&str>,
    ) -> Result<(RunRecord, bool), CreateRunError> {
        let mut state = self.state.lock().unwrap();
        let fingerprint = idempotency_key
            .map(|_| RunCreationFingerprint::new(*session_id, model_alias).hash_hex());
        if let (Some(key), Some(fingerprint)) = (idempotency_key, &fingerprint) {
            let map_key = (*session_id, key.to_owned());
            if let Some((existing_id, existing_fingerprint)) = state.run_idempotency.get(&map_key) {
                if existing_fingerprint != fingerprint {
                    return Err(CreateRunError::IdempotencyConflict);
                }
                return Ok((state.runs[existing_id].clone(), true));
            }
        }
        let session = state
            .sessions
            .get(session_id)
            .ok_or(CreateRunError::UnknownSession)?;
        if session.status == SessionStatus::Closed {
            return Err(CreateRunError::SessionClosed);
        }
        let (tenant, product) = (session.tenant.clone(), session.product.clone());
        if let Some(budget) = governing(&state.budgets, session_id, &tenant, &product)
            .into_iter()
            .find(|b| b.max_tokens.is_some_and(|max| b.consumed_tokens >= max))
        {
            return Err(CreateRunError::BudgetExceeded {
                scope_type: budget.scope_type.clone(),
                scope_ref: budget.scope_ref.clone(),
            });
        }
        let record = RunRecord {
            run_id: Uuid::new_v4(),
            session_id: *session_id,
            status: RunStatus::Started,
            execution_state: thalamus_core::RUN_EXECUTION_PENDING.to_owned(),
            model_alias: model_alias.map(str::to_owned),
            backend_id: None,
            started_at: OffsetDateTime::now_utc(),
            finished_at: None,
            execution_claimed_at: None,
            metadata: serde_json::json!({}),
        };
        if let (Some(key), Some(fingerprint)) = (idempotency_key, &fingerprint) {
            state.run_idempotency.insert(
                (*session_id, key.to_owned()),
                (record.run_id, fingerprint.clone()),
            );
        }
        state.runs.insert(record.run_id, record.clone());
        Ok((record, false))
    }

    fn cancel_run(&self, run_id: &Uuid) -> Result<Option<RunRecord>, String> {
        let mut state = self.state.lock().unwrap();
        Ok(state.runs.get_mut(run_id).map(|r| {
            if r.status == RunStatus::Started {
                r.status = RunStatus::Cancelled;
                r.finished_at = Some(OffsetDateTime::now_utc());
            }
            r.clone()
        }))
    }

    fn record_tool_decision(
        &self,
        input: &ToolDecision,
    ) -> Result<RecordOutcome, RecordToolDecisionError> {
        let mut state = self.state.lock().unwrap();
        let Some(session) = state.sessions.get(&input.session_id) else {
            return Err(RecordToolDecisionError::UnknownSession);
        };
        if let Some(key) = &input.idempotency_key {
            let tenant = session.tenant.clone();
            let fingerprint = ToolDecisionFingerprint::new(
                &tenant,
                &input.source_system,
                input.session_id,
                input.run_id,
                &input.tool,
                &input.decision,
            )
            .hash_hex();
            let map_key = (tenant, input.source_system.clone(), key.clone());
            if let Some((existing_id, existing_fingerprint)) =
                state.tool_decision_idempotency.get(&map_key).cloned()
            {
                return if existing_fingerprint == fingerprint {
                    Ok(RecordOutcome::Replayed(existing_id))
                } else {
                    Err(RecordToolDecisionError::IdempotencyConflict)
                };
            }
            let id = Uuid::new_v4();
            state.tool_decisions.push((id, input.tool.clone()));
            state
                .tool_decision_idempotency
                .insert(map_key, (id, fingerprint));
            return Ok(RecordOutcome::Created(id));
        }
        let id = Uuid::new_v4();
        state.tool_decisions.push((id, input.tool.clone()));
        Ok(RecordOutcome::Created(id))
    }

    fn record_approval(&self, input: &ApprovalInput) -> Result<RecordOutcome, RecordApprovalError> {
        let mut state = self.state.lock().unwrap();
        if let Some(key) = &input.idempotency_key {
            let Some(session_id) = input.session_id else {
                return Err(RecordApprovalError::UnknownSession);
            };
            let Some(session) = state.sessions.get(&session_id) else {
                return Err(RecordApprovalError::UnknownSession);
            };
            let tenant = session.tenant.clone();
            let fingerprint = ApprovalFingerprint::new(
                &tenant,
                &input.source_system,
                session_id,
                input.run_id,
                &input.subject,
                &input.decision,
            )
            .hash_hex();
            let map_key = (tenant, input.source_system.clone(), key.clone());
            if let Some((existing_id, existing_fingerprint)) =
                state.approval_idempotency.get(&map_key).cloned()
            {
                return if existing_fingerprint == fingerprint {
                    Ok(RecordOutcome::Replayed(existing_id))
                } else {
                    Err(RecordApprovalError::IdempotencyConflict)
                };
            }
            let id = Uuid::new_v4();
            state.approvals.push((id, input.subject.clone()));
            state
                .approval_idempotency
                .insert(map_key, (id, fingerprint));
            return Ok(RecordOutcome::Created(id));
        }
        let id = Uuid::new_v4();
        state.approvals.push((id, input.subject.clone()));
        Ok(RecordOutcome::Created(id))
    }

    fn record_evidence(&self, input: &EvidenceInput) -> Result<Uuid, String> {
        let mut state = self.state.lock().unwrap();
        let id = Uuid::new_v4();
        state.evidence.push((id, input.uri.clone()));
        Ok(id)
    }

    fn run_with_session(
        &self,
        run_id: &Uuid,
    ) -> Result<Option<(RunRecord, SessionRecord)>, String> {
        let state = self.state.lock().unwrap();
        Ok(state.runs.get(run_id).map(|run| {
            let session = state.sessions[&run.session_id].clone();
            (run.clone(), session)
        }))
    }

    fn claim_run_execution(
        &self,
        run_id: &Uuid,
    ) -> Result<(RunRecord, SessionRecord), ClaimRunError> {
        let mut state = self.state.lock().unwrap();
        let Some(run) = state.runs.get(run_id).cloned() else {
            return Err(ClaimRunError::UnknownRun);
        };
        let session = state.sessions[&run.session_id].clone();
        if session.status == SessionStatus::Closed {
            return Err(ClaimRunError::SessionClosed);
        }
        // A recovered interrupted execution is terminal unknown; never retry
        // the same run automatically (the provider may have billed it).
        if run.execution_state == thalamus_core::RUN_EXECUTION_OUTCOME_UNKNOWN {
            return Err(ClaimRunError::OutcomeUnknown);
        }
        // An executed run reports run_already_executed even after its status
        // turned terminal: the 1:1 violation is the more precise refusal.
        if run.execution_state != thalamus_core::RUN_EXECUTION_PENDING {
            return Err(ClaimRunError::AlreadyExecuted);
        }
        if run.status != RunStatus::Started {
            return Err(ClaimRunError::RunNotActive);
        }
        if let Some(budget) = governing(
            &state.budgets,
            &run.session_id,
            &session.tenant,
            &session.product,
        )
        .into_iter()
        .find(|b| b.max_tokens.is_some_and(|max| b.consumed_tokens >= max))
        {
            return Err(ClaimRunError::BudgetExceeded {
                scope_type: budget.scope_type.clone(),
                scope_ref: budget.scope_ref.clone(),
            });
        }
        let run = state.runs.get_mut(run_id).expect("run present above");
        run.execution_state = thalamus_core::RUN_EXECUTION_EXECUTING.to_owned();
        run.execution_claimed_at = Some(OffsetDateTime::now_utc());
        Ok((run.clone(), session))
    }

    fn recover_stale_run_executions(
        &self,
        stale_after_seconds: i64,
    ) -> Result<Vec<RunRecord>, String> {
        self.recover_stale(None, stale_after_seconds)
    }

    fn recover_stale_run_execution(
        &self,
        run_id: &Uuid,
        stale_after_seconds: i64,
    ) -> Result<Option<RunRecord>, String> {
        Ok(self
            .recover_stale(Some(*run_id), stale_after_seconds)?
            .into_iter()
            .next())
    }

    fn renew_run_execution_lease(&self, run_id: &Uuid) -> Result<bool, String> {
        let mut state = self.state.lock().unwrap();
        let Some(run) = state.runs.get_mut(run_id) else {
            return Ok(false);
        };
        if run.execution_state != thalamus_core::RUN_EXECUTION_EXECUTING {
            return Ok(false);
        }
        run.execution_claimed_at = Some(OffsetDateTime::now_utc());
        Ok(true)
    }

    fn finish_run_execution(
        &self,
        run_id: &Uuid,
        final_status: &str,
        outcome: &serde_json::Value,
    ) -> Result<(), String> {
        let mut state = self.state.lock().unwrap();
        if let Some(run) = state.runs.get_mut(run_id) {
            if !matches!(
                run.execution_state.as_str(),
                thalamus_core::RUN_EXECUTION_PENDING | thalamus_core::RUN_EXECUTION_EXECUTING
            ) {
                return Err("run was already finalized or recovered as outcome_unknown".to_owned());
            }
            run.status = match final_status {
                "completed" => RunStatus::Completed,
                "cancelled" => RunStatus::Cancelled,
                _ => RunStatus::Failed,
            };
            run.execution_state = thalamus_core::RUN_EXECUTION_EXECUTED.to_owned();
            run.finished_at = Some(OffsetDateTime::now_utc());
            if let (Some(meta), Some(new)) = (run.metadata.as_object_mut(), outcome.as_object()) {
                for (k, v) in new {
                    meta.insert(k.clone(), v.clone());
                }
            }
        }
        Ok(())
    }

    fn record_usage(&self, session_id: &Uuid, tokens: i64) -> Result<(), String> {
        let mut state = self.state.lock().unwrap();
        let Some(session) = state.sessions.get(session_id).cloned() else {
            return Ok(());
        };
        let session_ref = session_id.to_string();
        let product_ref = format!("{}/{}", session.tenant, session.product);
        for budget in state.budgets.iter_mut() {
            let governs = (budget.scope_type == "session" && budget.scope_ref == session_ref)
                || (budget.scope_type == "product" && budget.scope_ref == product_ref)
                || (budget.scope_type == "tenant" && budget.scope_ref == session.tenant);
            if governs {
                budget.consumed_tokens += tokens;
            }
        }
        Ok(())
    }

    fn session_limits(&self, id: &Uuid) -> Result<Option<SessionLimits>, String> {
        let state = self.state.lock().unwrap();
        let Some(session) = state.sessions.get(id) else {
            return Ok(None);
        };
        let budgets = governing(&state.budgets, id, &session.tenant, &session.product)
            .into_iter()
            .map(|b| BudgetLine {
                scope_type: b.scope_type.clone(),
                scope_ref: b.scope_ref.clone(),
                period: b.period.clone(),
                max_tokens: b.max_tokens,
                consumed_tokens: b.consumed_tokens,
                exhausted: b.max_tokens.is_some_and(|max| b.consumed_tokens >= max),
            })
            .collect();
        Ok(Some(SessionLimits {
            session_id: *id,
            status: session.status,
            budgets,
            context_policy_ref: thalamus_core::DEFAULT_CONTEXT_POLICY_REF.to_owned(),
            context_utilization_limit: thalamus_core::DEFAULT_CONTEXT_UTILIZATION_LIMIT,
        }))
    }
}

// === Durable (Postgres) implementation glue ===

#[cfg(feature = "postgres")]
impl SessionStore for thalamus_postgres_adapter::PostgresAudit {
    fn create_session_outcome(
        &self,
        input: &NewSession,
    ) -> Result<(SessionRecord, bool), CreateSessionError> {
        thalamus_postgres_adapter::PostgresAudit::create_session_outcome(
            self,
            &thalamus_postgres_adapter::NewSessionInput {
                tenant: input.tenant.clone(),
                product: input.product.clone(),
                workflow: input.workflow.clone(),
                principal: input.principal.clone(),
                delegation_token_id: input.delegation_token_id.clone(),
                governance_mode: input.governance_mode.clone(),
                repository: input.repository.clone(),
                branch: input.branch.clone(),
                source_system: input.source_system.clone(),
                idempotency_key: input.idempotency_key.clone(),
            },
        )
        .map_err(|e| match e {
            thalamus_postgres_adapter::CreateSessionError::IdempotencyConflict => {
                CreateSessionError::IdempotencyConflict
            }
            thalamus_postgres_adapter::CreateSessionError::Store(err) => {
                CreateSessionError::Store(err.to_string())
            }
        })
    }

    fn close_session(&self, id: &Uuid) -> Result<Option<SessionRecord>, String> {
        thalamus_postgres_adapter::PostgresAudit::close_session(self, id).map_err(|e| e.to_string())
    }

    fn create_run_outcome(
        &self,
        session_id: &Uuid,
        model_alias: Option<&str>,
        idempotency_key: Option<&str>,
    ) -> Result<(RunRecord, bool), CreateRunError> {
        thalamus_postgres_adapter::PostgresAudit::create_run_outcome(
            self,
            session_id,
            model_alias,
            idempotency_key,
        )
        .map_err(|e| match e {
            thalamus_postgres_adapter::CreateRunError::UnknownSession => {
                CreateRunError::UnknownSession
            }
            thalamus_postgres_adapter::CreateRunError::SessionClosed => {
                CreateRunError::SessionClosed
            }
            thalamus_postgres_adapter::CreateRunError::IdempotencyConflict => {
                CreateRunError::IdempotencyConflict
            }
            thalamus_postgres_adapter::CreateRunError::BudgetExceeded {
                scope_type,
                scope_ref,
            } => CreateRunError::BudgetExceeded {
                scope_type,
                scope_ref,
            },
            thalamus_postgres_adapter::CreateRunError::Store(err) => {
                CreateRunError::Store(err.to_string())
            }
        })
    }

    fn cancel_run(&self, run_id: &Uuid) -> Result<Option<RunRecord>, String> {
        thalamus_postgres_adapter::PostgresAudit::cancel_run(self, run_id)
            .map_err(|e| e.to_string())
    }

    fn session_limits(&self, id: &Uuid) -> Result<Option<SessionLimits>, String> {
        thalamus_postgres_adapter::PostgresAudit::session_limits(self, id)
            .map_err(|e| e.to_string())
    }

    fn record_tool_decision(
        &self,
        input: &ToolDecision,
    ) -> Result<RecordOutcome, RecordToolDecisionError> {
        thalamus_postgres_adapter::PostgresAudit::record_tool_decision(
            self,
            &input.session_id,
            input.run_id.as_ref(),
            &input.tool,
            &input.decision,
            &input.metadata,
            &input.source_system,
            input.idempotency_key.as_deref(),
        )
        .map_err(|e| match e {
            thalamus_postgres_adapter::RecordToolDecisionError::UnknownSession => {
                RecordToolDecisionError::UnknownSession
            }
            thalamus_postgres_adapter::RecordToolDecisionError::IdempotencyConflict => {
                RecordToolDecisionError::IdempotencyConflict
            }
            thalamus_postgres_adapter::RecordToolDecisionError::Store(err) => {
                RecordToolDecisionError::Store(err.to_string())
            }
        })
    }

    fn record_approval(&self, input: &ApprovalInput) -> Result<RecordOutcome, RecordApprovalError> {
        thalamus_postgres_adapter::PostgresAudit::record_approval(
            self,
            &thalamus_postgres_adapter::ApprovalRecordInput {
                session_id: input.session_id.as_ref(),
                run_id: input.run_id.as_ref(),
                subject: &input.subject,
                approver: &input.approver,
                decision: &input.decision,
                reason: input.reason.as_deref(),
                metadata: &input.metadata,
                source_system: &input.source_system,
                idempotency_key: input.idempotency_key.as_deref(),
            },
        )
        .map_err(|e| match e {
            thalamus_postgres_adapter::RecordApprovalError::UnknownSession => {
                RecordApprovalError::UnknownSession
            }
            thalamus_postgres_adapter::RecordApprovalError::IdempotencyConflict => {
                RecordApprovalError::IdempotencyConflict
            }
            thalamus_postgres_adapter::RecordApprovalError::Store(err) => {
                RecordApprovalError::Store(err.to_string())
            }
        })
    }

    fn record_evidence(&self, input: &EvidenceInput) -> Result<Uuid, String> {
        thalamus_postgres_adapter::PostgresAudit::record_evidence(
            self,
            input.run_id.as_ref(),
            &input.kind,
            &input.uri,
            &input.content_hash,
        )
        .map_err(|e| e.to_string())
    }

    fn run_with_session(
        &self,
        run_id: &Uuid,
    ) -> Result<Option<(RunRecord, SessionRecord)>, String> {
        thalamus_postgres_adapter::PostgresAudit::run_with_session(self, run_id)
            .map_err(|e| e.to_string())
    }

    fn claim_run_execution(
        &self,
        run_id: &Uuid,
    ) -> Result<(RunRecord, SessionRecord), ClaimRunError> {
        thalamus_postgres_adapter::PostgresAudit::claim_run_execution(self, run_id).map_err(|e| {
            match e {
                thalamus_postgres_adapter::ClaimRunError::UnknownRun => ClaimRunError::UnknownRun,
                thalamus_postgres_adapter::ClaimRunError::SessionClosed => {
                    ClaimRunError::SessionClosed
                }
                thalamus_postgres_adapter::ClaimRunError::RunNotActive => {
                    ClaimRunError::RunNotActive
                }
                thalamus_postgres_adapter::ClaimRunError::AlreadyExecuted => {
                    ClaimRunError::AlreadyExecuted
                }
                thalamus_postgres_adapter::ClaimRunError::OutcomeUnknown => {
                    ClaimRunError::OutcomeUnknown
                }
                thalamus_postgres_adapter::ClaimRunError::BudgetExceeded {
                    scope_type,
                    scope_ref,
                } => ClaimRunError::BudgetExceeded {
                    scope_type,
                    scope_ref,
                },
                thalamus_postgres_adapter::ClaimRunError::Store(err) => {
                    ClaimRunError::Store(err.to_string())
                }
            }
        })
    }

    fn finish_run_execution(
        &self,
        run_id: &Uuid,
        final_status: &str,
        outcome: &serde_json::Value,
    ) -> Result<(), String> {
        thalamus_postgres_adapter::PostgresAudit::finish_run_execution(
            self,
            run_id,
            final_status,
            outcome,
        )
        .map_err(|e| e.to_string())
    }

    fn recover_stale_run_executions(
        &self,
        stale_after_seconds: i64,
    ) -> Result<Vec<RunRecord>, String> {
        thalamus_postgres_adapter::PostgresAudit::recover_stale_run_executions(
            self,
            stale_after_seconds,
        )
        .map_err(|e| e.to_string())
    }

    fn recover_stale_run_execution(
        &self,
        run_id: &Uuid,
        stale_after_seconds: i64,
    ) -> Result<Option<RunRecord>, String> {
        thalamus_postgres_adapter::PostgresAudit::recover_stale_run_execution(
            self,
            run_id,
            stale_after_seconds,
        )
        .map_err(|e| e.to_string())
    }

    fn renew_run_execution_lease(&self, run_id: &Uuid) -> Result<bool, String> {
        thalamus_postgres_adapter::PostgresAudit::renew_run_execution_lease(self, run_id)
            .map_err(|e| e.to_string())
    }

    fn record_usage(&self, session_id: &Uuid, tokens: i64) -> Result<(), String> {
        thalamus_postgres_adapter::PostgresAudit::record_usage(self, session_id, tokens)
            .map_err(|e| e.to_string())
    }
}
