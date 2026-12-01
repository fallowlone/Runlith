//! F1: startup reconciliation of tasks stranded mid-chain. Only `SUBMITTED`
//! is routed (pure bookkeeping through the validated transition); states
//! that need a trusted verdict or a new execution are reported, never moved.
//!
//! A `RUNNING` task whose execution still has an OPEN attempt was stranded by
//! a daemon death mid-run (audit R085, R077, R129). The startup sweep runs
//! under the single-instance guarantee, so no live owner exists: it concludes
//! the attempt as failed with a recorded reason and parks the task `BLOCKED`
//! for an operator decision, never inventing a verdict or restarting work.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use agent_runtime::{AttemptId, AttemptOutcome, ExecutionId, ProviderRef};
use app_services::{FixedClock, RuntimeService, TaskService};
use storage_sqlite::EventType;
use task_domain::{Project, ProjectId, Task, TaskId, TaskState};

static COUNTER: AtomicU64 = AtomicU64::new(0);

struct TestDb {
    path: PathBuf,
}

impl TestDb {
    fn new() -> Self {
        let id = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir =
            std::env::temp_dir().join(format!("runlith-stranded-test-{}-{id}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("test dir");
        Self {
            path: dir.join("test.db"),
        }
    }

    fn service(&self) -> TaskService<FixedClock> {
        TaskService::open(&self.path, FixedClock(1_704_067_200_000)).expect("open service")
    }

    fn runtime(&self) -> RuntimeService<FixedClock> {
        RuntimeService::open(&self.path, FixedClock(1_704_067_200_000)).expect("open runtime")
    }
}

impl Drop for TestDb {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
        if let Some(parent) = self.path.parent() {
            let _ = std::fs::remove_dir(parent);
        }
    }
}

type Step = fn(&mut TaskService<FixedClock>, &TaskId);

/// Creates `id` in `project` and drives it to `target` through the
/// validated service operations.
fn task_in(
    service: &mut TaskService<FixedClock>,
    project: &str,
    id: &str,
    target: TaskState,
) -> TaskId {
    let project_id = ProjectId::new(project).unwrap();
    if service.store().get_project(&project_id).unwrap().is_none() {
        service
            .create_project(
                &Project::new(project_id.clone(), format!("project {project}")).unwrap(),
            )
            .unwrap();
    }
    let task = Task::draft(
        TaskId::new(id).unwrap(),
        project_id,
        format!("objective {id}"),
    )
    .unwrap();
    service.create_task(&task).unwrap();
    let id = task.id().clone();
    let steps: [(TaskState, Step); 7] = [
        (TaskState::Ready, |s, t| {
            s.mark_ready(t).unwrap();
        }),
        (TaskState::Claimed, |s, t| {
            s.claim(t).unwrap();
        }),
        (TaskState::Running, |s, t| {
            s.start(t).unwrap();
        }),
        (TaskState::Submitted, |s, t| {
            s.submit_result(t, "done").unwrap();
        }),
        (TaskState::AwaitingReview, |s, t| {
            s.route_to_review(t).unwrap();
        }),
        (TaskState::Verifying, |s, t| {
            s.begin_verification(t).unwrap();
        }),
        (TaskState::RetryReady, |s, t| {
            s.verification_failed(t, "REJECTED").unwrap();
        }),
    ];
    for (state, step) in steps {
        step(service, &id);
        if state == target {
            return id;
        }
    }
    id
}

fn state(service: &TaskService<FixedClock>, id: &TaskId) -> TaskState {
    service.get_task(id).unwrap().unwrap().state()
}

#[test]
fn rejected_task_does_not_prevent_recovery_of_later_tasks() {
    let db = TestDb::new();
    let mut service = db.service();
    let blocked = task_in(&mut service, "P-1", "T-first", TaskState::Submitted);
    let later = task_in(&mut service, "P-1", "T-later", TaskState::Submitted);
    let raw = rusqlite::Connection::open(&db.path).unwrap();
    raw.execute_batch(
        "CREATE TRIGGER reject_one_task BEFORE UPDATE OF state ON tasks
         WHEN OLD.id = 'T-first'
         BEGIN SELECT RAISE(ABORT, 'fixture rejected task'); END;",
    )
    .unwrap();

    let report = service.reconcile_stranded().unwrap();
    assert_eq!(report.routed.as_slice(), std::slice::from_ref(&later));
    assert!(matches!(report.failed.as_slice(), [(id, error)]
        if id == &blocked && error.contains("fixture rejected task")));
    assert_eq!(state(&service, &blocked), TaskState::Submitted);
    assert_eq!(state(&service, &later), TaskState::AwaitingReview);

    raw.execute_batch("DROP TRIGGER reject_one_task;").unwrap();
    assert_eq!(service.reconcile_stranded().unwrap().routed, [blocked]);
}

#[test]
fn sweep_routes_submitted_and_only_reports_the_rest() {
    let db = TestDb::new();
    let mut service = db.service();
    let submitted = task_in(&mut service, "P-1", "T-submitted", TaskState::Submitted);
    let awaiting = task_in(&mut service, "P-2", "T-awaiting", TaskState::AwaitingReview);
    let verifying = task_in(&mut service, "P-2", "T-verifying", TaskState::Verifying);
    let retry = task_in(&mut service, "P-1", "T-retry", TaskState::RetryReady);
    let running = task_in(&mut service, "P-1", "T-running", TaskState::Running);
    let ready = task_in(&mut service, "P-1", "T-ready", TaskState::Ready);

    let report = service.reconcile_stranded().unwrap();

    assert_eq!(report.routed, vec![submitted.clone()]);
    assert_eq!(state(&service, &submitted), TaskState::AwaitingReview);
    let mut reported: Vec<_> = report
        .needs_operator
        .iter()
        .map(|(id, s)| (id.clone(), *s))
        .collect();
    reported.sort_by(|a, b| a.0.as_str().cmp(b.0.as_str()));
    // The freshly routed task is not re-reported in the same pass.
    assert_eq!(
        reported,
        vec![
            (awaiting.clone(), TaskState::AwaitingReview),
            (retry.clone(), TaskState::RetryReady),
            (verifying.clone(), TaskState::Verifying),
        ]
    );
    assert_eq!(state(&service, &awaiting), TaskState::AwaitingReview);
    assert_eq!(state(&service, &verifying), TaskState::Verifying);
    assert_eq!(state(&service, &retry), TaskState::RetryReady);
    assert_eq!(state(&service, &running), TaskState::Running);
    assert_eq!(state(&service, &ready), TaskState::Ready);

    let routed_event = service
        .list_events_for_task(&submitted)
        .unwrap()
        .into_iter()
        .last()
        .unwrap();
    assert_eq!(
        routed_event.fact.provenance,
        "task-application-service/reconcile/route_to_review"
    );
}

#[test]
fn sweep_is_idempotent() {
    let db = TestDb::new();
    let mut service = db.service();
    let submitted = task_in(&mut service, "P-1", "T-1", TaskState::Submitted);
    service.reconcile_stranded().unwrap();
    let events_after_first = service.store().list_events_ordered().unwrap().len();
    let second = service.reconcile_stranded().unwrap();
    assert!(second.routed.is_empty());
    assert_eq!(
        second.needs_operator,
        vec![(submitted, TaskState::AwaitingReview)]
    );
    assert_eq!(
        service.store().list_events_ordered().unwrap().len(),
        events_after_first
    );
}

/// Seeds the durable footprint a SIGKILL mid provider run leaves behind: a
/// RUNNING task, its execution and one attempt with no conclusion.
fn running_task_with_open_attempt(
    db: &TestDb,
    task: &str,
    execution: &str,
    attempt: &str,
) -> (TaskId, ExecutionId, AttemptId) {
    let mut service = db.service();
    let task_id = task_in(&mut service, "P-OPEN", task, TaskState::Running);
    let execution_id = ExecutionId::new(execution).unwrap();
    let attempt_id = AttemptId::new(attempt).unwrap();
    let mut runtime = db.runtime();
    runtime
        .create_execution(execution_id.clone(), task_id.clone())
        .unwrap();
    runtime
        .create_attempt(
            &execution_id,
            attempt_id.clone(),
            ProviderRef::new("executor-a").unwrap(),
        )
        .unwrap();
    (task_id, execution_id, attempt_id)
}

#[test]
fn sweep_exposes_a_legacy_success_without_a_submission() {
    let db = TestDb::new();
    let (task_id, execution_id, attempt_id) =
        running_task_with_open_attempt(&db, "T-legacy", "E-legacy", "A-legacy");
    db.runtime()
        .conclude_attempt(
            &execution_id,
            &attempt_id,
            AttemptOutcome::Succeeded,
            "provider completed",
        )
        .unwrap();
    let mut tasks = db.service();
    let report = tasks.reconcile_stranded().unwrap();
    assert_eq!(
        report.needs_operator,
        [(task_id.clone(), TaskState::Blocked)]
    );
    assert!(report.interrupted.is_empty());
    assert_eq!(state(&tasks, &task_id), TaskState::Blocked);
    assert_eq!(
        db.runtime()
            .get_attempt(&attempt_id)
            .unwrap()
            .unwrap()
            .outcome(),
        Some(AttemptOutcome::Succeeded),
    );
    assert!(tasks
        .reconcile_stranded()
        .unwrap()
        .needs_operator
        .is_empty());
}

#[test]
fn sweep_concludes_open_attempt_of_dead_daemon_and_parks_the_task_blocked() {
    let db = TestDb::new();
    let (task_id, execution_id, attempt_id) =
        running_task_with_open_attempt(&db, "T-open", "E-open", "A-open");

    let report = db.service().reconcile_stranded().unwrap();

    // R129: no open attempt is left behind, so cancel, takeover and any new
    // attempt are no longer refused for good.
    let runtime = db.runtime();
    let execution = runtime.get_execution(&execution_id).unwrap().unwrap();
    let still_open: Vec<_> = execution
        .attempts()
        .iter()
        .filter(|attempt| attempt.is_open())
        .map(|attempt| attempt.id().to_string())
        .collect();
    assert!(
        still_open.is_empty(),
        "after the startup sweep the execution still has open attempt(s) {still_open:?}"
    );
    // The conclusion is recorded with its reason, never as success.
    let attempt = runtime.get_attempt(&attempt_id).unwrap().unwrap();
    assert_eq!(attempt.outcome(), Some(AttemptOutcome::Failed));
    let detail = attempt.detail().expect("conclusion records a reason");
    assert!(
        detail.contains("interrupted") && detail.contains("daemon"),
        "reason names the interruption: {detail}"
    );
    // R085/R077: the sweep reports the interrupted attempt and the task that
    // now awaits the operator.
    assert_eq!(report.interrupted.len(), 1);
    assert_eq!(report.interrupted[0].task_id, task_id);
    assert_eq!(report.interrupted[0].execution_id, execution_id);
    assert_eq!(report.interrupted[0].attempt_id, attempt_id);
    assert_eq!(
        report.needs_operator,
        vec![(task_id.clone(), TaskState::Blocked)]
    );
    assert_eq!(state(&db.service(), &task_id), TaskState::Blocked);

    // Both facts are journaled with the reconciler's provenance.
    let events = db.service().list_events_for_task(&task_id).unwrap();
    let concluded = events
        .iter()
        .find(|event| event.fact.event_type == EventType::AttemptConcluded)
        .expect("attempt.concluded is journaled");
    assert_eq!(concluded.fact.attempt_id.as_ref(), Some(&attempt_id));
    let blocked = events
        .iter()
        .find(|event| event.fact.event_type == EventType::Blocked)
        .expect("blocked is journaled");
    assert_eq!(blocked.fact.from_state, Some(TaskState::Running));
    assert_eq!(blocked.fact.to_state, Some(TaskState::Blocked));
    assert!(
        blocked
            .fact
            .reason
            .as_deref()
            .is_some_and(|reason| reason.contains("interrupted")),
        "block reason names the interruption: {:?}",
        blocked.fact.reason
    );
}

#[test]
fn sweep_of_interrupted_attempt_is_idempotent_and_leaves_the_task_resumable() {
    let db = TestDb::new();
    let (task_id, execution_id, _) =
        running_task_with_open_attempt(&db, "T-idem", "E-idem", "A-idem");
    let mut service = db.service();
    service.reconcile_stranded().unwrap();
    let events_after_first = service.store().list_events_ordered().unwrap().len();

    let second = service.reconcile_stranded().unwrap();

    assert!(second.interrupted.is_empty());
    assert_eq!(
        service.store().list_events_ordered().unwrap().len(),
        events_after_first
    );
    // The operator decides: BLOCKED -> RUNNING is the accepted path, and the
    // execution can then take an explicit new attempt.
    service.start(&task_id).unwrap();
    assert_eq!(state(&service, &task_id), TaskState::Running);
    db.runtime()
        .create_attempt(
            &execution_id,
            AttemptId::new("A-next").unwrap(),
            ProviderRef::new("executor-a").unwrap(),
        )
        .expect("a concluded execution accepts a new attempt");
}

#[test]
fn sweep_concludes_every_open_attempt_of_a_task_with_one_block() {
    let db = TestDb::new();
    let (task_id, first, _) = running_task_with_open_attempt(&db, "T-two", "E-two-1", "A-two-1");
    let second = ExecutionId::new("E-two-2").unwrap();
    let mut runtime = db.runtime();
    runtime
        .create_execution(second.clone(), task_id.clone())
        .unwrap();
    runtime
        .create_attempt(
            &second,
            AttemptId::new("A-two-2").unwrap(),
            ProviderRef::new("executor-a").unwrap(),
        )
        .unwrap();

    let report = db.service().reconcile_stranded().unwrap();

    assert_eq!(report.interrupted.len(), 2);
    for execution_id in [&first, &second] {
        let execution = db.runtime().get_execution(execution_id).unwrap().unwrap();
        assert!(execution
            .attempts()
            .iter()
            .all(|attempt| !attempt.is_open()));
    }
    assert_eq!(report.needs_operator, vec![(task_id, TaskState::Blocked)]);
}

#[test]
fn sweep_leaves_running_task_without_open_attempt_untouched() {
    let db = TestDb::new();
    let (task_id, execution_id, attempt_id) =
        running_task_with_open_attempt(&db, "T-done", "E-done", "A-done");
    db.runtime()
        .conclude_attempt(
            &execution_id,
            &attempt_id,
            AttemptOutcome::Failed,
            "provider failed",
        )
        .unwrap();
    let mut service = db.service();
    let events_before = service.store().list_events_ordered().unwrap().len();

    let report = service.reconcile_stranded().unwrap();

    assert!(report.interrupted.is_empty());
    assert!(report.needs_operator.is_empty());
    assert_eq!(state(&service, &task_id), TaskState::Running);
    assert_eq!(
        service.store().list_events_ordered().unwrap().len(),
        events_before
    );
}
