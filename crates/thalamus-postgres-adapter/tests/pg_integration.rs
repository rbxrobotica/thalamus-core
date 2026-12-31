//! Integration tests against a real Postgres. Skipped unless
//! `THALAMUS_TEST_DATABASE_URL` is set (e.g. a throwaway container):
//!
//! ```text
//! podman run --rm -d -e POSTGRES_PASSWORD=test -p 55432:5432 postgres:16
//! THALAMUS_TEST_DATABASE_URL=postgres://postgres:test@127.0.0.1:55432/postgres \
//!     cargo test -p thalamus-postgres-adapter -- --nocapture
//! ```

use time::OffsetDateTime;
use uuid::Uuid;

use thalamus_core::{AuditEvent, AuditId, AuditPort, RiskLevel, TraceId};
use thalamus_postgres_adapter::PostgresAudit;

fn test_url() -> Option<String> {
    std::env::var("THALAMUS_TEST_DATABASE_URL").ok()
}

/// Tests share one database; concurrent migration runs would race on DDL.
fn migrate_once(url: &str) {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        PostgresAudit::run_migrations(url).expect("migrate");
    });
}

fn pre_call_event(audit_id: AuditId) -> AuditEvent {
    AuditEvent::PreCallDecision {
        trace_id: TraceId(Uuid::new_v4()),
        audit_id,
        tenant: "rbx".to_owned(),
        product: "kulinaryos".to_owned(),
        workflow: "test".to_owned(),
        user: Some("ldamasio@gmail.com".to_owned()),
        policy_ref: "policy-test".to_owned(),
        decision: "Allow".to_owned(),
        backend: None,
        timestamp: OffsetDateTime::now_utc(),
    }
}

fn post_call_event(audit_id: AuditId) -> AuditEvent {
    AuditEvent::PostCallOutcome {
        trace_id: TraceId(Uuid::new_v4()),
        audit_id,
        status: "Valid".to_owned(),
        risk_class: RiskLevel::Low,
        executable_by_agent: true,
        schema_valid: true,
        timestamp: OffsetDateTime::now_utc(),
    }
}

#[test]
fn migrations_are_idempotent() {
    let Some(url) = test_url() else {
        eprintln!("skipped: THALAMUS_TEST_DATABASE_URL not set");
        return;
    };
    migrate_once(&url);
    let rerun = PostgresAudit::run_migrations(&url).expect("re-run");
    assert!(rerun.is_empty(), "re-run must apply nothing, got {rerun:?}");
}

#[test]
fn emit_chains_and_deduplicates() {
    let Some(url) = test_url() else {
        eprintln!("skipped: THALAMUS_TEST_DATABASE_URL not set");
        return;
    };
    migrate_once(&url);
    let store = PostgresAudit::connect(&url).expect("connect");

    let audit_id = AuditId(Uuid::new_v4());
    let pre = pre_call_event(audit_id.clone());
    let post = post_call_event(audit_id.clone());

    store.emit(pre.clone());
    store.emit(pre.clone()); // duplicate: must not create a second row
    store.emit(post.clone());
    assert!(store.healthy());

    let events = store.events_by_audit_id(&audit_id).expect("read back");
    assert_eq!(events.len(), 2, "duplicate emit must be deduplicated");
    assert!(matches!(events[0], AuditEvent::PreCallDecision { .. }));
    assert!(matches!(events[1], AuditEvent::PostCallOutcome { .. }));

    // Chain integrity: seq 1..2, previous_hash links, recomputable.
    let mut client = postgres::Client::connect(&url, postgres::NoTls).expect("psql");
    let rows = client
        .query(
            "SELECT seq, previous_hash, event_hash, payload::text
             FROM audit_events WHERE stream_id = $1 ORDER BY seq",
            &[&audit_id.0.to_string()],
        )
        .expect("chain rows");
    assert_eq!(rows.len(), 2);
    let seq1: i64 = rows[0].get(0);
    let prev1: String = rows[0].get(1);
    let hash1: String = rows[0].get(2);
    let seq2: i64 = rows[1].get(0);
    let prev2: String = rows[1].get(1);
    assert_eq!((seq1, seq2), (1, 2));
    assert_eq!(prev1, "");
    assert_eq!(prev2, hash1, "second event must chain to the first");
}

#[test]
fn audit_events_reject_mutation() {
    let Some(url) = test_url() else {
        eprintln!("skipped: THALAMUS_TEST_DATABASE_URL not set");
        return;
    };
    migrate_once(&url);
    let store = PostgresAudit::connect(&url).expect("connect");
    let audit_id = AuditId(Uuid::new_v4());
    store.emit(pre_call_event(audit_id.clone()));

    let mut client = postgres::Client::connect(&url, postgres::NoTls).expect("psql");
    let update = client.execute(
        "UPDATE audit_events SET event_type = 'tampered' WHERE stream_id = $1",
        &[&audit_id.0.to_string()],
    );
    assert!(update.is_err(), "append-only trigger must reject UPDATE");
    let delete = client.execute(
        "DELETE FROM audit_events WHERE stream_id = $1",
        &[&audit_id.0.to_string()],
    );
    assert!(delete.is_err(), "append-only trigger must reject DELETE");
}

#[test]
fn route_envelope_roundtrip_survives_reconnect() {
    let Some(url) = test_url() else {
        eprintln!("skipped: THALAMUS_TEST_DATABASE_URL not set");
        return;
    };
    migrate_once(&url);

    let audit_id = AuditId(Uuid::new_v4());
    let envelope = thalamus_core::Envelope {
        trace_id: TraceId(Uuid::new_v4()),
        audit_id: audit_id.clone(),
        backend_handle: thalamus_core::BackendHandle {
            id: "glm-5.2".to_owned(),
            backend_type: thalamus_core::BackendType::Model,
        },
        prompt: "prompt".to_owned(),
        authorized_context: vec![],
        redaction_applied: false,
        policy_ref: "policy-test".to_owned(),
        budget: thalamus_core::Budget {
            max_tokens: 1000,
            max_latency_ms: 30_000,
        },
        chat_payload: None,
    };
    let policy = thalamus_core::Policy {
        id: "policy-test".to_owned(),
        tenant: "rbx".to_owned(),
        product: "kulinaryos".to_owned(),
        workflow: "test".to_owned(),
        permitted_backends: vec![envelope.backend_handle.clone()],
        budget: envelope.budget.clone(),
        context_grants: vec![],
        redaction_rules: vec![],
        audit_required: true,
        risk_threshold: RiskLevel::High,
        require_run_correlation: false,
        prompt_profile: None,
    };

    {
        let store = PostgresAudit::connect(&url).expect("connect");
        store
            .store_route_envelope(&audit_id, &envelope, &policy)
            .expect("store");
        // Idempotent second store.
        store
            .store_route_envelope(&audit_id, &envelope, &policy)
            .expect("store again");
    } // drop = simulated restart

    let store = PostgresAudit::connect(&url).expect("reconnect");
    let record = store
        .route_envelope(&audit_id)
        .expect("read")
        .expect("record must survive reconnect");
    assert_eq!(record.envelope.prompt, "prompt");
    assert_eq!(record.policy.id, "policy-test");
}

// === Phase 3 slice 1: session/run lifecycle on the durable store ===

use thalamus_core::{RunStatus, SessionStatus};
use thalamus_postgres_adapter::{CreateRunError, NewSessionInput};

fn new_session_input(idempotency_key: Option<&str>) -> NewSessionInput {
    NewSessionInput {
        tenant: format!("t-{}", Uuid::new_v4()),
        product: "kulinaryos".to_owned(),
        workflow: "coding".to_owned(),
        principal: Some("ldamasio@gmail.com".to_owned()),
        delegation_token_id: Some("jti-1".to_owned()),
        governance_mode: "governed_llm_access".to_owned(),
        repository: Some("github.com/rbxrobotica/kulinaryos".to_owned()),
        branch: Some("feat/kds-button".to_owned()),
        source_system: "robson-code".to_owned(),
        idempotency_key: idempotency_key.map(str::to_owned),
    }
}

/// The ledger is what answers the audit question, so it must project every
/// column the governed path promises: who, which session, which model, tokens,
/// latency and cost.
#[test]
fn run_ledger_projects_the_audited_columns() {
    let Some(url) = test_url() else {
        eprintln!("skipped: THALAMUS_TEST_DATABASE_URL not set");
        return;
    };
    migrate_once(&url);
    let store = PostgresAudit::connect(&url).expect("connect");

    let session = store
        .create_session(&new_session_input(None))
        .expect("create session");
    let run = store
        .create_run(&session.session_id, Some("coding.standard"), None)
        .expect("create run");
    store
        .finish_run_execution(
            &run.run_id,
            "completed",
            &serde_json::json!({
                "audit_id": "audit-ledger",
                "usage": {"prompt_tokens": 12000, "completion_tokens": 3000, "total_tokens": 15000},
                "latency_ms": 4200,
                "cost_micros": 13800,
                "cost_basis": "metered",
                "cost_currency": "USD",
                "post_call_status": "Valid",
            }),
        )
        .expect("finalize");

    let mut client =
        postgres::Client::connect(&url, postgres::NoTls).expect("direct client for the view");
    let row = client
        .query_one(
            "SELECT principal, model_alias, prompt_tokens, completion_tokens, total_tokens,
                    latency_ms, cost_micros, cost_basis, cost_currency, status, audit_id,
                    repository, branch, monitored_cost_micros, monitored_cost_basis,
                    monitored_cost_currency, billed_cost_micros, reconciled_cost_micros,
                    cost_projection_version
             FROM run_ledger WHERE run_id = $1",
            &[&run.run_id],
        )
        .expect("ledger row");

    assert_eq!(
        row.get::<_, Option<String>>(0).as_deref(),
        Some("ldamasio@gmail.com")
    );
    assert_eq!(
        row.get::<_, Option<String>>(1).as_deref(),
        Some("coding.standard")
    );
    assert_eq!(row.get::<_, Option<i64>>(2), Some(12_000));
    assert_eq!(row.get::<_, Option<i64>>(3), Some(3_000));
    assert_eq!(row.get::<_, Option<i64>>(4), Some(15_000));
    assert_eq!(row.get::<_, Option<i64>>(5), Some(4_200));
    assert_eq!(row.get::<_, Option<i64>>(6), Some(13_800));
    assert_eq!(row.get::<_, Option<String>>(7).as_deref(), Some("metered"));
    assert_eq!(row.get::<_, Option<String>>(8).as_deref(), Some("USD"));
    assert_eq!(row.get::<_, String>(9), "completed");
    assert_eq!(
        row.get::<_, Option<String>>(10).as_deref(),
        Some("audit-ledger")
    );
    // "On what": the repo and branch the agent worked in.
    assert_eq!(
        row.get::<_, Option<String>>(11).as_deref(),
        Some("github.com/rbxrobotica/kulinaryos")
    );
    assert_eq!(
        row.get::<_, Option<String>>(12).as_deref(),
        Some("feat/kds-button")
    );
    // ADR-0031 canonical vocabulary: current price-book output is monitored
    // cost from observed usage; billed/reconciled stay explicitly NULL until
    // an external billing reconciliation supplies evidence.
    assert_eq!(row.get::<_, Option<i64>>(13), Some(13_800));
    assert_eq!(row.get::<_, Option<String>>(14).as_deref(), Some("metered"));
    assert_eq!(row.get::<_, Option<String>>(15).as_deref(), Some("USD"));
    assert_eq!(row.get::<_, Option<i64>>(16), None);
    assert_eq!(row.get::<_, Option<i64>>(17), None);
    assert_eq!(
        row.get::<_, Option<String>>(18).as_deref(),
        Some("run_metadata_v1")
    );

    // A cancelled run still reaches the ledger, priced from its partial usage.
    let partial = store
        .create_run(&session.session_id, Some("coding.standard"), None)
        .expect("create run");
    store
        .finish_run_execution(
            &partial.run_id,
            "cancelled",
            &serde_json::json!({
                "audit_id": "audit-partial",
                "backend_error": "cancelled",
                "partial_usage": {"prompt_tokens": 500, "completion_tokens": 10, "total_tokens": 510},
                "cost_micros": 322,
                "cost_basis": "metered",
                "cost_currency": "USD",
            }),
        )
        .expect("finalize cancelled");

    let row = client
        .query_one(
            "SELECT total_tokens, cost_micros, backend_error, status
             FROM run_ledger WHERE run_id = $1",
            &[&partial.run_id],
        )
        .expect("ledger row for the cancelled run");
    assert_eq!(row.get::<_, Option<i64>>(0), Some(510));
    assert_eq!(row.get::<_, Option<i64>>(1), Some(322));
    assert_eq!(
        row.get::<_, Option<String>>(2).as_deref(),
        Some("cancelled")
    );
    assert_eq!(row.get::<_, String>(3), "cancelled");
}

/// Attribution is optional: a caller that is not repository-bound records no
/// repo, and the ledger says so with NULL rather than inventing one.
#[test]
fn sessions_without_attribution_still_reach_the_ledger() {
    let Some(url) = test_url() else {
        eprintln!("skipped: THALAMUS_TEST_DATABASE_URL not set");
        return;
    };
    migrate_once(&url);
    let store = PostgresAudit::connect(&url).expect("connect");

    let mut input = new_session_input(None);
    input.repository = None;
    input.branch = None;
    let session = store.create_session(&input).expect("create session");
    assert_eq!(session.repository, None);
    let run = store
        .create_run(&session.session_id, Some("glm-test"), None)
        .expect("create run");

    let mut client = postgres::Client::connect(&url, postgres::NoTls).expect("direct client");
    let row = client
        .query_one(
            "SELECT repository, branch, principal FROM run_ledger WHERE run_id = $1",
            &[&run.run_id],
        )
        .expect("ledger row");
    assert_eq!(row.get::<_, Option<String>>(0), None);
    assert_eq!(row.get::<_, Option<String>>(1), None);
    // The attested field is present regardless.
    assert_eq!(
        row.get::<_, Option<String>>(2).as_deref(),
        Some("ldamasio@gmail.com")
    );
}

#[test]
fn session_run_lifecycle_and_closed_session_refusal() {
    let Some(url) = test_url() else {
        eprintln!("skipped: THALAMUS_TEST_DATABASE_URL not set");
        return;
    };
    migrate_once(&url);
    let store = PostgresAudit::connect(&url).expect("connect");

    let session = store
        .create_session(&new_session_input(None))
        .expect("create session");
    assert_eq!(session.status, SessionStatus::Open);

    let run = store
        .create_run(&session.session_id, Some("glm-5.2"), None)
        .expect("create run");
    assert_eq!(run.status, RunStatus::Started);
    assert_eq!(run.session_id, session.session_id);

    let cancelled = store
        .cancel_run(&run.run_id)
        .expect("cancel")
        .expect("run exists");
    assert_eq!(cancelled.status, RunStatus::Cancelled);
    assert!(cancelled.finished_at.is_some());

    let closed = store
        .close_session(&session.session_id)
        .expect("close")
        .expect("session exists");
    assert_eq!(closed.status, SessionStatus::Closed);

    let refused = store.create_run(&session.session_id, None, None);
    assert!(matches!(refused, Err(CreateRunError::SessionClosed)));
}

#[test]
fn budget_exhaustion_blocks_runs_and_shows_in_limits() {
    let Some(url) = test_url() else {
        eprintln!("skipped: THALAMUS_TEST_DATABASE_URL not set");
        return;
    };
    migrate_once(&url);
    let store = PostgresAudit::connect(&url).expect("connect");

    let input = new_session_input(None);
    let product_scope = format!("{}/{}", input.tenant, input.product);
    let session = store.create_session(&input).expect("create session");

    // Provision a product budget with headroom, consume it, then verify.
    let mut client = postgres::Client::connect(&url, postgres::NoTls).expect("psql");
    client
        .execute(
            "INSERT INTO budgets (scope_type, scope_ref, period, max_tokens)
             VALUES ('product', $1, 'total', 500)",
            &[&product_scope],
        )
        .expect("seed budget");

    let run = store.create_run(&session.session_id, None, None);
    assert!(run.is_ok(), "budget with headroom must allow runs");

    store
        .record_usage(&session.session_id, 500)
        .expect("record usage");

    let refused = store.create_run(&session.session_id, None, None);
    assert!(
        matches!(
            refused,
            Err(CreateRunError::BudgetExceeded { ref scope_type, .. }) if scope_type == "product"
        ),
        "exhausted budget must refuse runs, got {refused:?}"
    );

    let limits = store
        .session_limits(&session.session_id)
        .expect("limits")
        .expect("session exists");
    let line = limits
        .budgets
        .iter()
        .find(|b| b.scope_ref == product_scope)
        .expect("budget line present");
    assert!(line.exhausted);
    assert_eq!(line.consumed_tokens, 500);
    assert_eq!(limits.context_utilization_limit, 0.7);
}

#[test]
fn idempotent_session_and_run_creation_survive_replay() {
    let Some(url) = test_url() else {
        eprintln!("skipped: THALAMUS_TEST_DATABASE_URL not set");
        return;
    };
    migrate_once(&url);
    let store = PostgresAudit::connect(&url).expect("connect");

    let key = format!("idem-{}", Uuid::new_v4());
    let input = new_session_input(Some(&key));
    let first = store.create_session(&input).expect("first");
    let second = store.create_session(&input).expect("replay");
    assert_eq!(first.session_id, second.session_id);

    let other = store
        .create_session(&new_session_input(Some(&key)))
        .expect("same key under another tenant creates its own session");
    assert_ne!(first.session_id, other.session_id);

    let mut conflicting_input = new_session_input(Some(&key));
    conflicting_input.tenant = input.tenant.clone();
    conflicting_input.source_system = input.source_system.clone();
    conflicting_input.product = "different-product".to_owned();
    assert!(matches!(
        store.create_session(&conflicting_input),
        Err(thalamus_postgres_adapter::CreateSessionError::IdempotencyConflict)
    ));

    let run_key = format!("idem-run-{}", Uuid::new_v4());
    let run_a = store
        .create_run(&first.session_id, None, Some(&run_key))
        .expect("first run");
    let run_b = store
        .create_run(&first.session_id, None, Some(&run_key))
        .expect("replayed run");
    assert_eq!(run_a.run_id, run_b.run_id);

    let run_other = store
        .create_run(&other.session_id, None, Some(&run_key))
        .expect("same run key in another session creates its own run");
    assert_ne!(run_a.run_id, run_other.run_id);
    assert!(matches!(
        store.create_run(&first.session_id, Some("other-model"), Some(&run_key)),
        Err(CreateRunError::IdempotencyConflict)
    ));
}

// === Phase 3 slice 4: governance records on the durable store ===

#[test]
fn governance_records_persist_on_postgres() {
    let Some(url) = test_url() else {
        eprintln!("skipped: THALAMUS_TEST_DATABASE_URL not set");
        return;
    };
    migrate_once(&url);
    let store = PostgresAudit::connect(&url).expect("connect");

    let session = store
        .create_session(&new_session_input(None))
        .expect("session");
    let run = store
        .create_run(&session.session_id, None, None)
        .expect("run");

    let invocation = store
        .record_tool_decision(
            &session.session_id,
            Some(&run.run_id),
            "shell",
            "denied",
            &serde_json::json!({ "cmd": "redacted" }),
            "robson-code",
            None,
        )
        .expect("tool decision")
        .id();

    let missing = store.record_tool_decision(
        &Uuid::new_v4(),
        None,
        "shell",
        "allowed",
        &serde_json::json!({}),
        "robson-code",
        None,
    );
    assert!(
        matches!(
            missing,
            Err(thalamus_postgres_adapter::RecordToolDecisionError::UnknownSession)
        ),
        "unknown session must be refused"
    );

    let approval = store
        .record_approval(&thalamus_postgres_adapter::ApprovalRecordInput {
            session_id: Some(&session.session_id),
            run_id: Some(&run.run_id),
            subject: "patch:abc",
            approver: "ldamasio@gmail.com",
            decision: "approved",
            reason: Some("looks good"),
            metadata: &serde_json::json!({}),
            source_system: "robson-code",
            idempotency_key: None,
        })
        .expect("approval")
        .id();

    let evidence = store
        .record_evidence(
            Some(&run.run_id),
            "test-run",
            "s3://rbx-evidence/x",
            "deadbeef",
        )
        .expect("evidence");

    let mut client = postgres::Client::connect(&url, postgres::NoTls).expect("psql");
    let inv: i64 = client
        .query_one(
            "SELECT count(*) FROM tool_invocations WHERE invocation_id = $1 AND status = 'denied'",
            &[&invocation],
        )
        .unwrap()
        .get(0);
    let appr: i64 = client
        .query_one(
            "SELECT count(*) FROM approvals WHERE approval_id = $1 AND approver = 'ldamasio@gmail.com'",
            &[&approval],
        )
        .unwrap()
        .get(0);
    let evid: i64 = client
        .query_one(
            "SELECT count(*) FROM evidence_refs WHERE evidence_id = $1 AND content_hash = 'deadbeef'",
            &[&evidence],
        )
        .unwrap()
        .get(0);
    assert_eq!((inv, appr, evid), (1, 1, 1));
}

// === SLICE-T1: run-bound governed calls (durable claim + correlation) ===

use thalamus_postgres_adapter::ClaimRunError;

#[test]
fn run_execution_claim_is_one_to_one_and_records_governance_mode() {
    let Some(url) = test_url() else {
        eprintln!("skipped: THALAMUS_TEST_DATABASE_URL not set");
        return;
    };
    migrate_once(&url);
    let store = PostgresAudit::connect(&url).expect("connect");

    let session = store
        .create_session(&new_session_input(None))
        .expect("create session");
    assert_eq!(session.governance_mode, "governed_llm_access");

    let run = store
        .create_run(&session.session_id, Some("glm-test"), None)
        .expect("create run");
    assert_eq!(run.execution_state, "pending");

    // First claim wins and re-reads the pair under lock.
    let (claimed, owner) = store
        .claim_run_execution(&run.run_id)
        .expect("first claim succeeds");
    assert_eq!(claimed.execution_state, "executing");
    assert_eq!(owner.session_id, session.session_id);

    // Second claim is refused: 1:1 run <-> call.
    let second = store.claim_run_execution(&run.run_id);
    assert!(matches!(second, Err(ClaimRunError::AlreadyExecuted)));

    store
        .finish_run_execution(
            &run.run_id,
            "completed",
            &serde_json::json!({ "audit_id": "test" }),
        )
        .expect("finish");
    let (finished, _) = store
        .run_with_session(&run.run_id)
        .expect("lookup")
        .expect("run exists");
    assert_eq!(finished.status, RunStatus::Completed);
    assert_eq!(finished.execution_state, "executed");
    assert!(finished.finished_at.is_some());

    // A claim on a terminal-but-executed run still reports the 1:1 violation.
    let after = store.claim_run_execution(&run.run_id);
    assert!(matches!(after, Err(ClaimRunError::AlreadyExecuted)));

    // Cancelled-before-execution runs report run_not_active instead.
    let run2 = store
        .create_run(&session.session_id, None, None)
        .expect("create run2");
    store.cancel_run(&run2.run_id).expect("cancel");
    let refused = store.claim_run_execution(&run2.run_id);
    assert!(matches!(refused, Err(ClaimRunError::RunNotActive)));
}

// === Governance idempotency (master plan §3 slice 5) ===

use thalamus_postgres_adapter::{
    ApprovalRecordInput, RecordApprovalError, RecordToolDecisionError,
};

#[test]
fn tool_decision_idempotency_replay_returns_original_row() {
    let Some(url) = test_url() else {
        eprintln!("skipped: THALAMUS_TEST_DATABASE_URL not set");
        return;
    };
    migrate_once(&url);
    let store = PostgresAudit::connect(&url).expect("connect");

    let session = store
        .create_session(&new_session_input(None))
        .expect("session");
    let key = format!("k-{}", Uuid::new_v4());

    let first = store
        .record_tool_decision(
            &session.session_id,
            None,
            "shell",
            "denied",
            &serde_json::json!({ "cmd": "redacted" }),
            "robson-code",
            Some(&key),
        )
        .expect("first insert");
    assert!(matches!(first, thalamus_core::RecordOutcome::Created(_)));

    // Identical replay: same fingerprint, no new row.
    let second = store
        .record_tool_decision(
            &session.session_id,
            None,
            "shell",
            "denied",
            &serde_json::json!({ "cmd": "redacted, but metadata is excluded from the fingerprint anyway" }),
            "robson-code",
            Some(&key),
        )
        .expect("replay");
    assert!(matches!(second, thalamus_core::RecordOutcome::Replayed(_)));
    assert_eq!(first.id(), second.id());

    let mut client = postgres::Client::connect(&url, postgres::NoTls).expect("psql");
    let count: i64 = client
        .query_one(
            "SELECT count(*) FROM tool_invocations WHERE invocation_id = $1",
            &[&first.id()],
        )
        .unwrap()
        .get(0);
    assert_eq!(count, 1, "replay must not create a second row");
}

#[test]
fn tool_decision_idempotency_conflict_on_mismatched_payload() {
    let Some(url) = test_url() else {
        eprintln!("skipped: THALAMUS_TEST_DATABASE_URL not set");
        return;
    };
    migrate_once(&url);
    let store = PostgresAudit::connect(&url).expect("connect");

    let session = store
        .create_session(&new_session_input(None))
        .expect("session");
    let key = format!("k-{}", Uuid::new_v4());

    store
        .record_tool_decision(
            &session.session_id,
            None,
            "shell",
            "denied",
            &serde_json::json!({}),
            "robson-code",
            Some(&key),
        )
        .expect("first insert");

    // Same key, different decision -> different fingerprint -> conflict.
    let conflict = store.record_tool_decision(
        &session.session_id,
        None,
        "shell",
        "allowed",
        &serde_json::json!({}),
        "robson-code",
        Some(&key),
    );
    assert!(matches!(
        conflict,
        Err(RecordToolDecisionError::IdempotencyConflict)
    ));
}

#[test]
fn tool_decision_idempotency_scoped_by_tenant_and_source_system() {
    let Some(url) = test_url() else {
        eprintln!("skipped: THALAMUS_TEST_DATABASE_URL not set");
        return;
    };
    migrate_once(&url);
    let store = PostgresAudit::connect(&url).expect("connect");

    // Two sessions get distinct random tenants (new_session_input), so the
    // same key under each session must not collide.
    let session_a = store
        .create_session(&new_session_input(None))
        .expect("session a");
    let session_b = store
        .create_session(&new_session_input(None))
        .expect("session b");
    let key = format!("k-{}", Uuid::new_v4());

    let a = store
        .record_tool_decision(
            &session_a.session_id,
            None,
            "shell",
            "denied",
            &serde_json::json!({}),
            "robson-code",
            Some(&key),
        )
        .expect("tenant a insert");
    let b = store
        .record_tool_decision(
            &session_b.session_id,
            None,
            "shell",
            "denied",
            &serde_json::json!({}),
            "robson-code",
            Some(&key),
        )
        .expect("tenant b insert");
    assert_ne!(a.id(), b.id(), "different tenants must not collide");
    assert!(matches!(a, thalamus_core::RecordOutcome::Created(_)));
    assert!(matches!(b, thalamus_core::RecordOutcome::Created(_)));

    // Same tenant, same key, different source_system must also not collide.
    let c = store
        .record_tool_decision(
            &session_a.session_id,
            None,
            "shell",
            "denied",
            &serde_json::json!({}),
            "other-app",
            Some(&key),
        )
        .expect("different source_system insert");
    assert!(matches!(c, thalamus_core::RecordOutcome::Created(_)));
    assert_ne!(a.id(), c.id());
}

#[test]
fn tool_decision_idempotency_concurrent_requests_do_not_duplicate() {
    let Some(url) = test_url() else {
        eprintln!("skipped: THALAMUS_TEST_DATABASE_URL not set");
        return;
    };
    migrate_once(&url);
    let store = std::sync::Arc::new(PostgresAudit::connect(&url).expect("connect"));

    let session = store
        .create_session(&new_session_input(None))
        .expect("session");
    let key = format!("k-{}", Uuid::new_v4());

    let mut handles = Vec::new();
    for _ in 0..8 {
        let store = store.clone();
        let session_id = session.session_id;
        let key = key.clone();
        handles.push(std::thread::spawn(move || {
            store.record_tool_decision(
                &session_id,
                None,
                "shell",
                "denied",
                &serde_json::json!({}),
                "robson-code",
                Some(&key),
            )
        }));
    }

    let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    // No result may surface a raw unique_violation: every outcome is either
    // Created (the winner) or Replayed (everyone else), never a store error.
    let ids: Vec<Uuid> = results
        .into_iter()
        .map(|r| {
            r.expect("no unique-violation leaks past the ON CONFLICT handling")
                .id()
        })
        .collect();
    assert!(
        ids.iter().all(|id| *id == ids[0]),
        "all concurrent replays must resolve to the same row: {ids:?}"
    );

    let mut client = postgres::Client::connect(&url, postgres::NoTls).expect("psql");
    let count: i64 = client
        .query_one(
            "SELECT count(*) FROM tool_invocations WHERE invocation_id = $1",
            &[&ids[0]],
        )
        .unwrap()
        .get(0);
    assert_eq!(count, 1, "concurrent replays must produce exactly one row");
}

#[test]
fn approval_idempotency_requires_and_validates_session() {
    let Some(url) = test_url() else {
        eprintln!("skipped: THALAMUS_TEST_DATABASE_URL not set");
        return;
    };
    migrate_once(&url);
    let store = PostgresAudit::connect(&url).expect("connect");

    // idempotency_key present, session unknown -> UnknownSession (this is
    // the store-level existence check; the HTTP layer additionally refuses
    // idempotency_key without any session_id at all, before reaching here).
    let unknown = Uuid::new_v4();
    let key = format!("k-{}", Uuid::new_v4());
    let refused = store.record_approval(&ApprovalRecordInput {
        session_id: Some(&unknown),
        run_id: None,
        subject: "patch:abc",
        approver: "ldamasio@gmail.com",
        decision: "approved",
        reason: None,
        metadata: &serde_json::json!({}),
        source_system: "robson-code",
        idempotency_key: Some(&key),
    });
    assert!(matches!(refused, Err(RecordApprovalError::UnknownSession)));

    // Valid session: replay returns the same row; a differing reason alone
    // (excluded from the fingerprint) does not trigger a conflict.
    let session = store
        .create_session(&new_session_input(None))
        .expect("session");
    let first = store
        .record_approval(&ApprovalRecordInput {
            session_id: Some(&session.session_id),
            run_id: None,
            subject: "patch:abc",
            approver: "ldamasio@gmail.com",
            decision: "approved",
            reason: Some("looks good"),
            metadata: &serde_json::json!({}),
            source_system: "robson-code",
            idempotency_key: Some(&key),
        })
        .expect("first insert");
    let replay = store
        .record_approval(&ApprovalRecordInput {
            session_id: Some(&session.session_id),
            run_id: None,
            subject: "patch:abc",
            approver: "ldamasio@gmail.com",
            decision: "approved",
            reason: Some("a completely different reason string"),
            metadata: &serde_json::json!({ "unrelated": true }),
            source_system: "robson-code",
            idempotency_key: Some(&key),
        })
        .expect("replay");
    assert!(matches!(replay, thalamus_core::RecordOutcome::Replayed(_)));
    assert_eq!(first.id(), replay.id());

    // Same key, different decision -> conflict.
    let conflict = store.record_approval(&ApprovalRecordInput {
        session_id: Some(&session.session_id),
        run_id: None,
        subject: "patch:abc",
        approver: "ldamasio@gmail.com",
        decision: "rejected",
        reason: None,
        metadata: &serde_json::json!({}),
        source_system: "robson-code",
        idempotency_key: Some(&key),
    });
    assert!(matches!(
        conflict,
        Err(RecordApprovalError::IdempotencyConflict)
    ));
}

#[test]
fn governance_no_idempotency_key_is_unaffected() {
    let Some(url) = test_url() else {
        eprintln!("skipped: THALAMUS_TEST_DATABASE_URL not set");
        return;
    };
    migrate_once(&url);
    let store = PostgresAudit::connect(&url).expect("connect");

    let session = store
        .create_session(&new_session_input(None))
        .expect("session");

    // Two calls with identical payload and no idempotency_key must create
    // two independent rows — the old unscoped contract is untouched.
    let a = store
        .record_tool_decision(
            &session.session_id,
            None,
            "shell",
            "denied",
            &serde_json::json!({}),
            "robson-code",
            None,
        )
        .expect("first");
    let b = store
        .record_tool_decision(
            &session.session_id,
            None,
            "shell",
            "denied",
            &serde_json::json!({}),
            "robson-code",
            None,
        )
        .expect("second");
    assert_ne!(a.id(), b.id());

    // Approval without idempotency_key never validates session_id, even for
    // an unknown one (unchanged legacy behavior).
    let unknown = Uuid::new_v4();
    let approval = store
        .record_approval(&ApprovalRecordInput {
            session_id: Some(&unknown),
            run_id: None,
            subject: "patch:xyz",
            approver: "ldamasio@gmail.com",
            decision: "approved",
            reason: None,
            metadata: &serde_json::json!({}),
            source_system: "robson-code",
            idempotency_key: None,
        })
        .expect("approval without idempotency_key skips session validation");
    assert!(matches!(approval, thalamus_core::RecordOutcome::Created(_)));
}

#[test]
fn session_and_run_idempotency_survive_restart_and_token_rotation() {
    let Some(url) = test_url() else {
        eprintln!("skipped: THALAMUS_TEST_DATABASE_URL not set");
        return;
    };
    migrate_once(&url);
    let store = PostgresAudit::connect(&url).expect("connect");

    let session_key = format!("restart-session-{}", Uuid::new_v4());
    let input = new_session_input(Some(&session_key));
    let first = store.create_session(&input).expect("first session");

    // A restarted bridge gets a fresh delegated token (new jti) for the same
    // verified principal and client app. The logical session key must replay
    // the original session, not conflict on the ephemeral token id.
    drop(store);
    let store = PostgresAudit::connect(&url).expect("reconnect");
    let mut rotated = new_session_input(Some(&session_key));
    rotated.tenant = input.tenant.clone();
    rotated.product = input.product.clone();
    rotated.workflow = input.workflow.clone();
    rotated.principal = input.principal.clone();
    rotated.source_system = input.source_system.clone();
    rotated.repository = input.repository.clone();
    rotated.branch = input.branch.clone();
    rotated.delegation_token_id = Some("jti-rotated".to_owned());
    let replayed = store.create_session(&rotated).expect("replay session");
    assert_eq!(first.session_id, replayed.session_id);

    let run_key = format!("restart-run-{}", Uuid::new_v4());
    let run_a = store
        .create_run(&first.session_id, Some("glm-test"), Some(&run_key))
        .expect("first run");
    drop(store);
    let store = PostgresAudit::connect(&url).expect("reconnect again");
    let run_b = store
        .create_run(&first.session_id, Some("glm-test"), Some(&run_key))
        .expect("replayed run");
    assert_eq!(run_a.run_id, run_b.run_id);
    assert!(matches!(
        store.create_run(&first.session_id, Some("another-model"), Some(&run_key)),
        Err(CreateRunError::IdempotencyConflict)
    ));
}

#[test]
fn stale_executing_run_recovers_as_outcome_unknown_without_reexecution() {
    let Some(url) = test_url() else {
        eprintln!("skipped: THALAMUS_TEST_DATABASE_URL not set");
        return;
    };
    migrate_once(&url);
    let store = PostgresAudit::connect(&url).expect("connect");
    let session = store
        .create_session(&new_session_input(None))
        .expect("session");
    let run = store
        .create_run(&session.session_id, Some("glm-test"), None)
        .expect("run");
    let (claimed, _) = store.claim_run_execution(&run.run_id).expect("claim");
    assert_eq!(claimed.execution_state, "executing");
    assert!(claimed.execution_claimed_at.is_some());

    // Simulate a crash 20 minutes ago.
    let mut client = postgres::Client::connect(&url, postgres::NoTls).expect("direct client");
    client
        .execute(
            "UPDATE runs SET execution_claimed_at = now() - interval '20 minutes' WHERE run_id = $1",
            &[&run.run_id],
        )
        .expect("age claim");
    let recovered = store.recover_stale_run_executions(900).expect("recover");
    assert_eq!(recovered.len(), 1);
    let recovered = &recovered[0];
    assert_eq!(recovered.run_id, run.run_id);
    assert_eq!(recovered.status, RunStatus::Failed);
    assert_eq!(recovered.execution_state, "outcome_unknown");
    assert_eq!(
        recovered
            .metadata
            .get("backend_error")
            .and_then(|v| v.as_str()),
        Some("execution_interrupted")
    );
    assert_eq!(
        recovered
            .metadata
            .get("outcome_unknown")
            .and_then(|v| v.as_bool()),
        Some(true)
    );
    assert!(recovered.finished_at.is_some());
    // Recovery is idempotent and the same run is never automatically retried.
    assert!(store
        .recover_stale_run_executions(900)
        .expect("again")
        .is_empty());
    assert!(matches!(
        store.claim_run_execution(&run.run_id),
        Err(ClaimRunError::OutcomeUnknown)
    ));
    // A late finalize from the paused original instance must not overwrite
    // the recovered outcome_unknown with a completed status/cost.
    assert!(store
        .finish_run_execution(
            &run.run_id,
            "completed",
            &serde_json::json!({"audit_id": "late", "cost_micros": 999}),
        )
        .is_err());
    let still_unknown = store
        .run_with_session(&run.run_id)
        .expect("lookup")
        .expect("run exists")
        .0;
    assert_eq!(still_unknown.execution_state, "outcome_unknown");
    assert_eq!(still_unknown.status, RunStatus::Failed);
    let ledger = client
        .query_one(
            "SELECT status, execution_state, outcome_unknown, backend_error,
                    monitored_cost_micros, billed_cost_micros
             FROM run_ledger WHERE run_id = $1",
            &[&run.run_id],
        )
        .expect("ledger recovered run");
    assert_eq!(ledger.get::<_, String>(0), "failed");
    assert_eq!(ledger.get::<_, String>(1), "outcome_unknown");
    assert_eq!(ledger.get::<_, Option<String>>(2).as_deref(), Some("true"));
    assert_eq!(
        ledger.get::<_, Option<String>>(3).as_deref(),
        Some("execution_interrupted")
    );
    assert_eq!(ledger.get::<_, Option<i64>>(4), None);
    assert_eq!(ledger.get::<_, Option<i64>>(5), None);
}

#[test]
fn heartbeat_renewal_keeps_active_run_from_stale_recovery() {
    let Some(url) = test_url() else {
        eprintln!("skipped: THALAMUS_TEST_DATABASE_URL not set");
        return;
    };
    migrate_once(&url);
    let store = PostgresAudit::connect(&url).expect("connect");
    let session = store
        .create_session(&new_session_input(None))
        .expect("session");
    let run = store
        .create_run(&session.session_id, Some("glm-test"), None)
        .expect("run");
    store.claim_run_execution(&run.run_id).expect("claim");

    // Simulate a live execution whose claim started 20 minutes ago: a
    // heartbeat renewal must make it fresh again before recovery sweeps.
    let mut client = postgres::Client::connect(&url, postgres::NoTls).expect("direct client");
    client
        .execute(
            "UPDATE runs SET execution_claimed_at = now() - interval '20 minutes' WHERE run_id = $1",
            &[&run.run_id],
        )
        .expect("age claim");
    assert!(store
        .renew_run_execution_lease(&run.run_id)
        .expect("renew active lease"));
    let age_seconds: f64 = client
        .query_one(
            "SELECT EXTRACT(EPOCH FROM (now() - execution_claimed_at))::float8
             FROM runs WHERE run_id = $1",
            &[&run.run_id],
        )
        .expect("read renewed claim age")
        .get(0);
    assert!(
        age_seconds < 5.0,
        "heartbeat must refresh the claim timestamp, age={age_seconds}s"
    );
    assert!(
        store
            .recover_stale_run_executions(900)
            .expect("recover")
            .is_empty(),
        "active heartbeat must prevent stale recovery"
    );

    store
        .finish_run_execution(&run.run_id, "completed", &serde_json::json!({}))
        .expect("finish");
    assert!(
        !store
            .renew_run_execution_lease(&run.run_id)
            .expect("renew after finish"),
        "finished runs must not be renewed"
    );
    assert!(
        !store
            .renew_run_execution_lease(&Uuid::new_v4())
            .expect("renew unknown"),
        "unknown runs must not be renewed"
    );
}

#[test]
fn replay_outcomes_and_closed_session_run_replay() {
    let Some(url) = test_url() else {
        eprintln!("skipped: THALAMUS_TEST_DATABASE_URL not set");
        return;
    };
    migrate_once(&url);
    let store = PostgresAudit::connect(&url).expect("connect");
    let key = format!("outcome-{}", Uuid::new_v4());
    let input = new_session_input(Some(&key));
    let (first, first_replayed) = store.create_session_outcome(&input).expect("first");
    assert!(!first_replayed, "fresh session is not a replay");
    let (second, second_replayed) = store.create_session_outcome(&input).expect("replay");
    assert!(second_replayed, "identical retry is a replay");
    assert_eq!(first.session_id, second.session_id);

    let run_key = format!("outcome-run-{}", Uuid::new_v4());
    let (run, run_replayed) = store
        .create_run_outcome(&first.session_id, Some("glm-test"), Some(&run_key))
        .expect("fresh run");
    assert!(!run_replayed);
    let (run_again, run_again_replayed) = store
        .create_run_outcome(&first.session_id, Some("glm-test"), Some(&run_key))
        .expect("replay run");
    assert!(run_again_replayed);
    assert_eq!(run.run_id, run_again.run_id);

    // Closing the session must still replay an already-created run by key
    // (checked before the closed-session refusal), while a new turn key is
    // refused. The Bridge relies on this ordering to avoid duplicate runs.
    store.close_session(&first.session_id).expect("close");
    let replayed_after_close = store
        .create_run(&first.session_id, Some("glm-test"), Some(&run_key))
        .expect("existing run replays after close");
    assert_eq!(replayed_after_close.run_id, run.run_id);
    assert!(matches!(
        store.create_run(
            &first.session_id,
            Some("glm-test"),
            Some(&format!("new-turn-{}", Uuid::new_v4())),
        ),
        Err(CreateRunError::SessionClosed)
    ));
}

#[test]
fn concurrent_session_and_run_idempotency_collapses_to_one_row() {
    let Some(url) = test_url() else {
        eprintln!("skipped: THALAMUS_TEST_DATABASE_URL not set");
        return;
    };
    migrate_once(&url);
    let store = std::sync::Arc::new(PostgresAudit::connect(&url).expect("connect"));

    let tenant = format!("concurrent-{}", Uuid::new_v4());
    let session_key = format!("concurrent-session-{}", Uuid::new_v4());
    let workers = 8;
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(workers));
    let handles: Vec<_> = (0..workers)
        .map(|_| {
            let store = store.clone();
            let barrier = barrier.clone();
            let tenant = tenant.clone();
            let key = session_key.clone();
            std::thread::spawn(move || {
                let mut input = new_session_input(Some(&key));
                input.tenant = tenant;
                barrier.wait();
                store.create_session(&input).expect("concurrent session")
            })
        })
        .collect();
    let sessions: Vec<_> = handles
        .into_iter()
        .map(|handle| handle.join().expect("join"))
        .collect();
    let session_id = sessions[0].session_id;
    assert!(sessions.iter().all(|s| s.session_id == session_id));

    let mut conflicting = new_session_input(Some(&session_key));
    conflicting.tenant = tenant.clone();
    conflicting.product = "different-product".to_owned();
    assert!(matches!(
        store.create_session(&conflicting),
        Err(thalamus_postgres_adapter::CreateSessionError::IdempotencyConflict)
    ));

    let run_key = format!("concurrent-run-{}", Uuid::new_v4());
    let workers = 8;
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(workers));
    let handles: Vec<_> = (0..workers)
        .map(|_| {
            let store = store.clone();
            let barrier = barrier.clone();
            let key = run_key.clone();
            std::thread::spawn(move || {
                barrier.wait();
                store
                    .create_run(&session_id, Some("glm-test"), Some(&key))
                    .expect("concurrent run")
            })
        })
        .collect();
    let runs: Vec<_> = handles
        .into_iter()
        .map(|handle| handle.join().expect("join"))
        .collect();
    let run_id = runs[0].run_id;
    assert!(runs.iter().all(|r| r.run_id == run_id));
    assert!(matches!(
        store.create_run(&session_id, Some("other-model"), Some(&run_key)),
        Err(CreateRunError::IdempotencyConflict)
    ));
}

#[test]
fn legacy_idempotency_keys_migrate_without_cross_source_leak() {
    let Some(url) = test_url() else {
        eprintln!("skipped: THALAMUS_TEST_DATABASE_URL not set");
        return;
    };
    // A throwaway database lets the test apply migrations 0001..0007, insert
    // rows as the pre-0008 schema wrote them, and then apply 0008 for real.
    let admin_url = url.split('?').next().unwrap_or(&url);
    let base = &admin_url[..admin_url.rfind('/').expect("database path")];
    let database = format!("thalamus_mig_{}", Uuid::new_v4().simple());
    let mut admin = postgres::Client::connect(&url, postgres::NoTls).expect("admin connect");
    admin
        .batch_execute(&format!("CREATE DATABASE {database}"))
        .expect("create temp database");
    let temp_url = format!("{base}/{database}");

    let result = std::panic::catch_unwind(|| {
        let mut client =
            postgres::Client::connect(&temp_url, postgres::NoTls).expect("temp connect");
        client
            .batch_execute(
                "CREATE TABLE schema_migrations (
                    version text PRIMARY KEY,
                    applied_at timestamptz NOT NULL DEFAULT now()
                )",
            )
            .expect("migrations table");
        for (version, sql) in [
            (
                "0001_audit_schema",
                include_str!("../migrations/0001_audit_schema.sql"),
            ),
            (
                "0002_lifecycle_idempotency",
                include_str!("../migrations/0002_lifecycle_idempotency.sql"),
            ),
            (
                "0003_governed_calls",
                include_str!("../migrations/0003_governed_calls.sql"),
            ),
            (
                "0004_maintenance_grants",
                include_str!("../migrations/0004_maintenance_grants.sql"),
            ),
            (
                "0005_governance_idempotency",
                include_str!("../migrations/0005_governance_idempotency.sql"),
            ),
            (
                "0006_run_ledger",
                include_str!("../migrations/0006_run_ledger.sql"),
            ),
            (
                "0007_session_attribution",
                include_str!("../migrations/0007_session_attribution.sql"),
            ),
        ] {
            let mut tx = client.transaction().expect("tx");
            tx.batch_execute(sql).expect("legacy migration");
            tx.execute(
                "INSERT INTO schema_migrations (version) VALUES ($1)",
                &[&version],
            )
            .expect("record migration");
            tx.commit().expect("commit migration");
        }
        let legacy_session = Uuid::new_v4();
        let legacy_run = Uuid::new_v4();
        client
            .execute(
                "INSERT INTO sessions
                    (session_id, tenant, product, workflow, principal,
                     delegation_token_id, governance_mode, idempotency_key)
                 VALUES ($1, 'rbx', 'kulinaryos', 'coding', 'ldamasio@gmail.com',
                         'jti-legacy', 'governed_llm_access', 'legacy-key-1')",
                &[&legacy_session],
            )
            .expect("legacy session");
        client
            .execute(
                "INSERT INTO runs
                    (run_id, session_id, model_alias, idempotency_key)
                 VALUES ($1, $2, 'glm-test', 'legacy-run-key-1')",
                &[&legacy_run, &legacy_session],
            )
            .expect("legacy run");
        drop(client);

        let applied = PostgresAudit::run_migrations(&temp_url).expect("apply migrations");
        assert_eq!(
            applied,
            vec![
                "0008_idempotency_scoping".to_owned(),
                "0009_run_execution_recovery".to_owned(),
                "0010_run_ledger_finops".to_owned(),
            ]
        );

        let mut check =
            postgres::Client::connect(&temp_url, postgres::NoTls).expect("check connect");
        let (source, _fingerprint): (String, Option<String>) = {
            let row = check
                .query_one(
                    "SELECT source_system, idempotency_fingerprint FROM sessions
                     WHERE session_id = $1",
                    &[&legacy_session],
                )
                .expect("legacy row");
            (row.get(0), row.get(1))
        };
        assert_eq!(source, "", "legacy rows keep unknown source_system");
        drop(check);

        let store = PostgresAudit::connect(&temp_url).expect("store connect");
        assert!(store.get_session(&legacy_session).expect("get").is_some());

        // Same unknown-source caller replays the legacy session.
        let mut legacy_replay = new_session_input(Some("legacy-key-1"));
        legacy_replay.tenant = "rbx".to_owned();
        legacy_replay.source_system = String::new();
        legacy_replay.delegation_token_id = Some("jti-legacy".to_owned());
        let replayed = store.create_session(&legacy_replay).expect("legacy replay");
        assert_eq!(replayed.session_id, legacy_session);

        // A new verified client app using the same key must get its own
        // session, never inherit the unknown legacy owner's session.
        let mut scoped = new_session_input(Some("legacy-key-1"));
        scoped.tenant = "rbx".to_owned();
        scoped.source_system = "rbx-agent-bridge".to_owned();
        let fresh = store.create_session(&scoped).expect("scoped session");
        assert_ne!(fresh.session_id, legacy_session);

        // Legacy run key remains replayable under its owning session.
        let run_replay = store
            .create_run(&legacy_session, Some("glm-test"), Some("legacy-run-key-1"))
            .expect("legacy run replay");
        assert_eq!(run_replay.run_id, legacy_run);
        drop(store);
    });

    admin
        .batch_execute(&format!("DROP DATABASE IF EXISTS {database} WITH (FORCE)"))
        .expect("drop temp database");
    if let Err(payload) = result {
        std::panic::resume_unwind(payload);
    }
}
