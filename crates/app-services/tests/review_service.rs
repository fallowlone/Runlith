//! Review authority service wiring (TASK-0145 phase c2): presence
//! gates every setting change and B1 review, nonces chain through the
//! store, supersession auto-chains to the live head, and admission
//! decides from durable state.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use agent_runtime::{AttemptId, Execution, ExecutionId, ProviderRef};
use app_services::{
    B1ReviewInput, DenyPresence, FixedClock, FreshPresenceProof, PresenceAuthority, PresenceError,
    ReviewAdmissionDecision, ReviewAdmissionQuery, ReviewService, ReviewServiceError,
    TestPresenceAuthority,
};
use storage_sqlite::{EventType, NewJournalEvent, SqliteStore};
use task_domain::{Project, ProjectId, Task, TaskId};

static COUNTER: AtomicU64 = AtomicU64::new(0);

const NOW: u64 = 1_700_000_000_000;
const MAX_AGE: u64 = 86_400_000;

fn sha(byte: u8) -> String {
    format!("sha256:{}", (byte as char).to_string().repeat(64))
}

fn open_store(name: &str) -> (SqliteStore, PathBuf) {
    let id = COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!(
        "runlith-review-service-{name}-{}-{id}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("db.sqlite");
    (SqliteStore::open(&path).unwrap(), path)
}

fn seed_task(store: &mut SqliteStore) -> Task {
    let project = Project::new(ProjectId::new("P-SVC").unwrap(), "svc").unwrap();
    store.create_project(&project).unwrap();
    let task = Task::draft(
        TaskId::new("T-SVC").unwrap(),
        project.id().clone(),
        "review me",
    )
    .unwrap();
    store.create_task(&task).unwrap();
    let execution_id = ExecutionId::new("E-SVC").unwrap();
    let mut execution = Execution::begin(execution_id.clone(), task.id().clone());
    let stamp = "2026-09-23T12:00:00Z".to_owned();
    let event = |kind: EventType, attempt: Option<AttemptId>| NewJournalEvent {
        event_type: kind,
        task_id: Some(task.id().clone()),
        project_id: Some(task.project_id().clone()),
        from_state: None,
        to_state: None,
        reason: None,
        correlation_id: "review-service-test".to_owned(),
        causation_id: "review-service-test".to_owned(),
        occurred_at: stamp.clone(),
        provenance: "app-services/test".to_owned(),
        execution_id: Some(execution_id.clone()),
        attempt_id: attempt,
        attempt_outcome: None,
        workspace_id: None,
        from_workspace_state: None,
        to_workspace_state: None,
        plan_revision: None,
    };
    store
        .create_execution_with_event(&execution, &event(EventType::ExecutionCreated, None))
        .unwrap();
    let attempt_id = AttemptId::new("A-SVC").unwrap();
    execution
        .start_attempt(
            attempt_id.clone(),
            ProviderRef::new("test-provider").unwrap(),
        )
        .unwrap();
    let attempt = execution.get_attempt(&attempt_id).unwrap().clone();
    store
        .create_attempt_with_event(
            &attempt,
            &event(EventType::AttemptCreated, Some(attempt_id)),
        )
        .unwrap();
    store.get_task(task.id()).unwrap().unwrap()
}

fn scoped_policy() -> policy::TestMutationPolicyRevision {
    let policy = policy::TestMutationPolicy::scoped_reviewed(
        vec!["tests/unit.rs".to_owned()],
        vec!["cargo-test-unit".to_owned()],
    )
    .unwrap();
    policy::TestMutationPolicyRevision::new(7, policy).unwrap()
}

fn review_input(record_id: &str, supersedes: Option<String>) -> B1ReviewInput {
    B1ReviewInput {
        record_id: record_id.to_owned(),
        task_id: "T-SVC".to_owned(),
        requirement_revision: "rev-1".to_owned(),
        base_manifest: sha(b'a'),
        candidate_manifest: sha(b'b'),
        changed_inputs: vec!["tests/unit.rs".to_owned()],
        affected_checks: vec!["cargo-test-unit".to_owned()],
        policy_revision: 7,
        policy_fingerprint: scoped_policy().fingerprint().to_owned(),
        profile_id: "owner-primary".to_owned(),
        profile_revision: 1,
        reviewer_input_digest: sha(b'd'),
        reviewer_verdict: evaluation::ReviewVerdictName::Approved,
        implementer_execution_id: "E-SVC".to_owned(),
        implementer_attempt_id: "A-SVC".to_owned(),
        implementer_admission_ref: "runner-admission-1".to_owned(),
        rationale: "covers the changed check".to_owned(),
        evidence_refs: vec!["effect-1".to_owned()],
        supersedes,
    }
}

fn query() -> ReviewAdmissionQuery {
    ReviewAdmissionQuery {
        task_id: "T-SVC".to_owned(),
        policy: scoped_policy(),
        profile: policy::ReviewerProfile::new("owner-primary", 1, "key:platform-1").unwrap(),
        path: "tests/unit.rs".to_owned(),
        check: "cargo-test-unit".to_owned(),
        requirement_revision: "rev-1".to_owned(),
        base_manifest: sha(b'a'),
        candidate_manifest: sha(b'b'),
        changed_inputs: vec!["tests/unit.rs".to_owned()],
        affected_checks: vec!["cargo-test-unit".to_owned()],
        max_age_ms: MAX_AGE,
    }
}

#[test]
fn setting_change_mints_proof_and_appends_revision() {
    let (mut store, _path) = open_store("setting-ok");
    seed_task(&mut store);
    let mut service = ReviewService::attach(store, FixedClock(NOW));
    let presence = TestPresenceAuthority::new(NOW);
    let first = service
        .change_review_path(&presence, "T-SVC", policy::ReviewPath::B1)
        .unwrap();
    assert_eq!(first.revision(), 1);
    let second = service
        .change_review_path(&presence, "T-SVC", policy::ReviewPath::B2)
        .unwrap();
    assert_eq!(second.revision(), 2);
    assert_eq!(*second.path(), policy::ReviewPath::B2);
}

#[test]
fn setting_change_without_presence_refuses() {
    let (store, _path) = open_store("setting-deny");
    let mut service = ReviewService::attach(store, FixedClock(NOW));
    let error = service
        .change_review_path(&DenyPresence, "T-SVC", policy::ReviewPath::B1)
        .unwrap_err();
    assert!(matches!(
        error,
        ReviewServiceError::Presence(PresenceError::ControlHostUnavailable)
    ));
}

struct FixedProof(FreshPresenceProof);

impl PresenceAuthority for FixedProof {
    fn prove(&self, _operation: &str, _digest: &str) -> Result<FreshPresenceProof, PresenceError> {
        Ok(self.0.clone())
    }
}

#[test]
fn returned_presence_proof_must_match_the_requested_operation_and_digest() {
    let (mut store, path) = open_store("binding-mismatch");
    seed_task(&mut store);
    let mut service = ReviewService::attach(store, FixedClock(NOW));
    let operation =
        ReviewService::<FixedClock>::setting_change_operation(1, &policy::ReviewPath::B1);
    let presence = TestPresenceAuthority::new(NOW);
    for operation in [operation.as_str(), "another-operation"] {
        let proof = FixedProof(presence.prove(operation, &sha(b'f')).unwrap());
        assert!(matches!(
            service.change_review_path(&proof, "T-SVC", policy::ReviewPath::B1),
            Err(ReviewServiceError::Presence(PresenceError::MalformedProof(
                _
            ))),
        ));
    }
    service
        .change_review_path(&presence, "T-SVC", policy::ReviewPath::B1)
        .unwrap();
    drop(service);
    std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
}

#[test]
fn failed_review_persistence_leaves_the_proof_available_for_an_exact_retry() {
    let (mut store, path) = open_store("atomic-review");
    seed_task(&mut store);
    store
        .record_reviewer_profile(
            &policy::ReviewerProfile::new("owner-primary", 1, "key:platform-1").unwrap(),
        )
        .unwrap();
    let mut service = ReviewService::attach(store, FixedClock(NOW));
    let presence = TestPresenceAuthority::new(NOW);
    service
        .change_review_path(&presence, "T-SVC", policy::ReviewPath::B1)
        .unwrap();

    let mut oversized = review_input("review-oversized", None);
    oversized.evidence_refs = (0..128)
        .map(|index| format!("effect-{index:03}-{}", "x".repeat(245)))
        .collect();
    let error = service.record_b1_review(&presence, oversized).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("encoded review evidence refs exceeds"),
        "{error}"
    );

    let input = review_input("review-retry", None);
    let operation = ReviewService::<FixedClock>::b1_review_operation(&input.record_id);
    let proof = FixedProof(
        presence
            .prove(&operation, &input.reviewer_input_digest)
            .unwrap(),
    );
    let fault = rusqlite::Connection::open(&path).unwrap();
    fault
        .execute_batch(
            "CREATE TRIGGER reject_review_for_test BEFORE INSERT ON review_records
         BEGIN SELECT RAISE(ABORT, 'injected failure'); END;",
        )
        .unwrap();
    assert!(service.record_b1_review(&proof, input.clone()).is_err());
    fault
        .execute_batch("DROP TRIGGER reject_review_for_test;")
        .unwrap();
    let accepted = service.record_b1_review(&proof, input).unwrap();
    assert_eq!(accepted.reviewer_nonce(), proof.0.nonce());
    drop(fault);
    drop(service);
    std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
}

#[test]
fn stale_presence_proof_refuses() {
    let (store, _path) = open_store("setting-stale");
    let mut service = ReviewService::attach(store, FixedClock(NOW + 600_000));
    let presence = TestPresenceAuthority::new(NOW);
    let error = service
        .change_review_path(&presence, "T-SVC", policy::ReviewPath::B1)
        .unwrap_err();
    assert!(matches!(error, ReviewServiceError::StalePresence { .. }));
}

#[test]
fn b1_review_chains_to_live_head() {
    let (mut store, _path) = open_store("review-chain");
    seed_task(&mut store);
    store
        .record_reviewer_profile(
            &policy::ReviewerProfile::new("owner-primary", 1, "key:platform-1").unwrap(),
        )
        .unwrap();
    let mut service = ReviewService::attach(store, FixedClock(NOW));
    let presence = TestPresenceAuthority::new(NOW);
    service
        .change_review_path(&presence, "T-SVC", policy::ReviewPath::B1)
        .unwrap();
    let first = service
        .record_b1_review(&presence, review_input("review-1", None))
        .unwrap();
    assert_eq!(first.supersedes(), None);
    let second = service
        .record_b1_review(&presence, review_input("review-2", None))
        .unwrap();
    assert_eq!(second.supersedes(), Some("review-1"));
}

#[test]
fn b1_review_with_dead_parent_refuses() {
    let (mut store, _path) = open_store("review-dead");
    seed_task(&mut store);
    store
        .record_reviewer_profile(
            &policy::ReviewerProfile::new("owner-primary", 1, "key:platform-1").unwrap(),
        )
        .unwrap();
    let mut service = ReviewService::attach(store, FixedClock(NOW));
    let presence = TestPresenceAuthority::new(NOW);
    service
        .change_review_path(&presence, "T-SVC", policy::ReviewPath::B1)
        .unwrap();
    service
        .record_b1_review(&presence, review_input("review-1", None))
        .unwrap();
    service
        .invalidate_review("review-1", "superseded-policy")
        .unwrap();
    let error = service
        .record_b1_review(
            &presence,
            review_input("review-2", Some("review-1".to_owned())),
        )
        .unwrap_err();
    assert!(matches!(error, ReviewServiceError::ParentNotLive(_)));
}

#[test]
fn b1_review_without_setting_refuses() {
    let (mut store, _path) = open_store("review-nosetting");
    seed_task(&mut store);
    let mut service = ReviewService::attach(store, FixedClock(NOW));
    let presence = TestPresenceAuthority::new(NOW);
    let error = service
        .record_b1_review(&presence, review_input("review-1", None))
        .unwrap_err();
    assert!(matches!(error, ReviewServiceError::NoSettingForTask(_)));
}

#[test]
fn b1_review_under_b2_setting_refuses() {
    let (mut store, _path) = open_store("review-b2");
    seed_task(&mut store);
    let mut service = ReviewService::attach(store, FixedClock(NOW));
    let presence = TestPresenceAuthority::new(NOW);
    service
        .change_review_path(&presence, "T-SVC", policy::ReviewPath::B2)
        .unwrap();
    let error = service
        .record_b1_review(&presence, review_input("review-1", None))
        .unwrap_err();
    assert!(matches!(error, ReviewServiceError::SettingPathNotB1 { .. }));
}

#[test]
fn admission_flows_through_service() {
    let (mut store, _path) = open_store("admission-flow");
    seed_task(&mut store);
    store
        .record_reviewer_profile(
            &policy::ReviewerProfile::new("owner-primary", 1, "key:platform-1").unwrap(),
        )
        .unwrap();
    let mut service = ReviewService::attach(store, FixedClock(NOW));
    assert!(matches!(
        service.admission_for_task(query()).unwrap(),
        ReviewAdmissionDecision::Deny { .. }
    ));
    let presence = TestPresenceAuthority::new(NOW);
    service
        .change_review_path(&presence, "T-SVC", policy::ReviewPath::B1)
        .unwrap();
    assert_eq!(
        service.admission_for_task(query()).unwrap(),
        ReviewAdmissionDecision::BlockedOnReview
    );
    service
        .record_b1_review(&presence, review_input("review-1", None))
        .unwrap();
    assert_eq!(
        service.admission_for_task(query()).unwrap(),
        ReviewAdmissionDecision::Admit
    );
    service
        .change_review_path(&presence, "T-SVC", policy::ReviewPath::B1)
        .unwrap();
    assert_eq!(
        service.admission_for_task(query()).unwrap(),
        ReviewAdmissionDecision::BlockedOnReview
    );
    let fresh = service
        .record_b1_review(&presence, review_input("review-2", None))
        .unwrap();
    assert_eq!(fresh.supersedes(), None);
    assert_eq!(
        service.admission_for_task(query()).unwrap(),
        ReviewAdmissionDecision::Admit
    );
}
