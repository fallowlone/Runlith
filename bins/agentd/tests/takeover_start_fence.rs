//! A task parked BLOCKED by an ACTIVE takeover record (ADR-0027 TASK-0169
//! amendment) leaves that state only through the takeover return or
//! abandonment paths. A generic lifecycle START arriving over the wire must
//! be refused while the takeover fence is up, and the later takeover
//! reconciliation must not trip over a RUNNING task with an ACTIVE record.

use std::sync::atomic::{AtomicU64, Ordering};

use agentd::dispatch::dispatch;
use app_services::{FixedClock, HumanDecisionService, TaskService};
use ipc_contracts::proto::{
    task_core_request, task_core_response, BusinessErrorCode, LifecycleRequest, TaskCoreRequest,
    TaskLifecycleOp,
};
use plan_domain::{
    planning_evidence_key, EvidenceRef, HumanContinuation, HumanDecisionReason, PlanBranchId,
    PlanningInputSnapshot, RiskClass, ScopeBound,
};
use storage_sqlite::{NewHumanDecisionRequest, PlanningRunState, SqliteStore};
use task_domain::{Project, ProjectId, Task, TaskId, TaskState};

static COUNTER: AtomicU64 = AtomicU64::new(0);

const NOW: u64 = 1_800_000_000_000;
const EXPIRY: u64 = NOW + 3_600_000;

struct TestDb {
    dir: std::path::PathBuf,
    path: std::path::PathBuf,
}

impl TestDb {
    fn new() -> Self {
        let id = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "runlith-takeover-start-fence-{}-{id}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        Self {
            path: dir.join("takeover.db"),
            dir,
        }
    }
}

impl Drop for TestDb {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Seeds a RUNNING task and a RESOLVED takeover human decision for it
/// (same shape as crates/app-services/tests/takeover.rs).
fn seed(store: &mut SqliteStore) -> (TaskId, plan_domain::HumanDecisionRequestId) {
    let project = ProjectId::new("proj-takeover-fence").unwrap();
    store
        .create_project(&Project::new(project.clone(), "takeover start fence".to_owned()).unwrap())
        .unwrap();
    let mut task = Task::draft(
        TaskId::new("task-takeover-fence").unwrap(),
        project,
        "ship the widget".to_owned(),
    )
    .unwrap();
    task.mark_ready().unwrap();
    task.claim().unwrap();
    task.start().unwrap();
    store.create_task(&task).unwrap();
    let task_id = task.id().clone();

    let branch = PlanBranchId::new("branch-takeover-fence").unwrap();
    let gate_evidence = vec![EvidenceRef::new("takeover-gate-fence").unwrap()];
    let scope = || ScopeBound::new(vec!["repo:src".to_owned()]).unwrap();
    let snapshot = PlanningInputSnapshot::new(
        branch.clone(),
        task_id.as_str().to_owned(),
        0,
        scope(),
        RiskClass::Low,
        vec![],
        gate_evidence.clone(),
        vec![],
        None,
        "policy:takeover-fence".to_owned(),
    )
    .unwrap();
    let run = store
        .start_human_gate_planning_run(&snapshot, &planning_evidence_key(&gate_evidence), NOW)
        .unwrap();
    let hdr = store
        .publish_planning_input_and_create_human_decision(
            &run,
            &snapshot,
            NewHumanDecisionRequest {
                task_id: task_id.clone(),
                plan_branch_id: branch,
                reason: HumanDecisionReason::PlannerBlocked,
                risk: RiskClass::Low,
                affected_scope: scope(),
                options: vec![HumanContinuation::Takeover],
                recommendation: None,
                evidence: gate_evidence,
                proposal_hash: None,
                approved_proposal: None,
                plan_head: 0,
                planning_input_snapshot_id: snapshot.id.clone(),
                planning_input_fingerprint: snapshot.input_fingerprint.clone(),
                policy_fingerprint: "policy:takeover-fence".to_owned(),
                expires_at_ms: Some(EXPIRY + 3_600_000),
            },
            NOW + 10,
        )
        .unwrap();
    store
        .finish_planning_run(
            &run.id,
            run.generation,
            PlanningRunState::Succeeded,
            NOW + 20,
        )
        .unwrap();
    store
        .resolve_human_decision(
            &hdr.id,
            HumanContinuation::Takeover,
            "human:operator",
            NOW + 30,
        )
        .unwrap();
    (task_id, hdr.id)
}

#[test]
fn generic_start_is_refused_while_takeover_is_active() {
    let db = TestDb::new();
    let (task_id, hdr_id) = {
        let mut store = SqliteStore::open(&db.path).unwrap();
        seed(&mut store)
    };

    // Admit the takeover: the task parks BLOCKED and the record is ACTIVE.
    let mut decisions =
        HumanDecisionService::attach(SqliteStore::open(&db.path).unwrap(), FixedClock(NOW + 40));
    decisions.apply_takeover(&hdr_id, EXPIRY).unwrap();
    let mut tasks = TaskService::open(&db.path, FixedClock(NOW + 50)).unwrap();
    assert_eq!(
        tasks.get_task(&task_id).unwrap().unwrap().state(),
        TaskState::Blocked,
        "setup: admit_takeover must park the task"
    );

    // A generic client START (the same wire path agentctl `task start` uses).
    let response = dispatch(
        &mut tasks,
        TaskCoreRequest {
            payload: Some(task_core_request::Payload::Lifecycle(LifecycleRequest {
                task_id: task_id.as_str().to_owned(),
                op: TaskLifecycleOp::Start as i32,
                reason: String::new(),
            })),
        },
        None,
    );

    let state = tasks.get_task(&task_id).unwrap().unwrap().state();
    match response.payload {
        Some(task_core_response::Payload::Error(error)) => {
            assert_eq!(
                error.code,
                BusinessErrorCode::Conflict as i32,
                "typed takeover refusal expected, got {error:?}"
            );
            assert!(
                error.message.contains("takeover"),
                "refusal must name the takeover fence, got {:?}",
                error.message
            );
        }
        other => panic!("START of a takeover-fenced task must be refused, got {other:?}"),
    }
    assert_eq!(
        state,
        TaskState::Blocked,
        "task with an ACTIVE takeover record must stay BLOCKED"
    );

    // The fence leaves the takeover consistent: the expiry reconciler
    // abandons the record instead of failing on a RUNNING task.
    drop(decisions);
    let mut late =
        HumanDecisionService::attach(SqliteStore::open(&db.path).unwrap(), FixedClock(EXPIRY + 1));
    let abandoned = late.reconcile_takeover_expiry(None).unwrap();
    assert_eq!(abandoned.len(), 1, "the expired record must be abandoned");
    assert_eq!(
        tasks.get_task(&task_id).unwrap().unwrap().state(),
        TaskState::Running,
        "abandonment unparks the task through the takeover path"
    );
}
