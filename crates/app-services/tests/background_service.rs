use app_services::background_service::{BackgroundService, DefineRequest};
use background::model::{BackgroundError, CapabilityScope, RoutineState, RunStatus};
use background_contract::fixtures;
use storage_sqlite::SqliteStore;

fn service() -> (BackgroundService<SqliteStore>, std::path::PathBuf) {
    let db =
        std::env::temp_dir().join(format!("runlith-bgsvc-{}-{}.sqlite", std::process::id(), {
            use std::sync::atomic::{AtomicU64, Ordering};
            static C: AtomicU64 = AtomicU64::new(0);
            C.fetch_add(1, Ordering::SeqCst)
        }));
    (BackgroundService::new(SqliteStore::open(&db).unwrap()), db)
}

fn request() -> DefineRequest {
    DefineRequest {
        name: "nightly".into(),
        objective: "verify state".into(),
        interval_seconds: 3600,
        capability_scope: CapabilityScope::ReadOnly,
        budget_max_runs: 2,
        author_ref: "agent-a".into(),
    }
}

#[test]
fn unauthorized_routine_never_ticks() {
    let (mut svc, db) = service();
    let def = svc.define(request(), 1_000).unwrap();
    assert_eq!(def.state, RoutineState::Proposed);
    let runs = svc.tick(9_999, "evidence:tick").unwrap();
    assert!(
        runs.is_empty(),
        "proposed routine must not run with UI closed"
    );
    std::fs::remove_file(db).ok();
}

#[test]
fn user_presence_blocks_scheduled_runs_without_consuming_budget() {
    let (mut service, db) = service();
    let definition = service.define(request(), 1_000).unwrap();
    service
        .authorize(&definition.id, "operator", 1_000)
        .unwrap();
    let before = service.get(&definition.id).unwrap();
    assert!(service.tick_blocked(2_000, " ").is_err());
    assert_eq!(service.get(&definition.id).unwrap(), before);
    assert!(service.list_runs(&definition.id).unwrap().is_empty());
    assert!(matches!(
        service.tick_blocked(i64::MAX as u64, "user_presence_required"),
        Err(BackgroundError::InvalidInput(_))
    ));
    assert_eq!(service.get(&definition.id).unwrap(), before);
    assert!(service.list_runs(&definition.id).unwrap().is_empty());
    let runs = service
        .tick_blocked(2_000, "user_presence_required")
        .unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].status, RunStatus::Blocked);
    assert_eq!(
        runs[0].evidence_ref.as_deref(),
        Some("user_presence_required")
    );
    assert_eq!(service.get(&definition.id).unwrap().runs_completed, 0);
    drop(service);
    let reopened = BackgroundService::new(SqliteStore::open(&db).unwrap());
    assert_eq!(reopened.list_runs(&definition.id).unwrap(), runs);
    assert_eq!(reopened.get(&definition.id).unwrap().runs_completed, 0);
    drop(reopened);
    std::fs::remove_file(db).unwrap();
}

#[test]
fn self_authorization_refused_then_operator_authorizes_and_ticks() {
    let (mut svc, db) = service();
    let def = svc.define(request(), 1_000).unwrap();
    let err = svc.authorize(&def.id, "agent-a", 1_000).unwrap_err();
    assert!(matches!(err, BackgroundError::SelfAuthorization(_)));
    svc.authorize(&def.id, "operator", 1_000).unwrap();
    let runs = svc.tick(2_000, "evidence:tick").unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].status, RunStatus::Blocked);
    assert_eq!(
        runs[0].evidence_ref.as_deref(),
        Some("no_executor_configured")
    );
    assert_eq!(
        svc.get(&def.id).unwrap().runs_completed,
        0,
        "no budget consumed"
    );
    // Not due again until interval passes.
    assert!(svc.tick(3_000, "evidence:tick").unwrap().is_empty());
    let runs = svc.tick(2_000 + 3_600_000, "evidence:tick").unwrap();
    assert!(runs.is_empty());
    // Blocked runs never exhaust the budget.
    assert_eq!(svc.get(&def.id).unwrap().state, RoutineState::Authorized);
    std::fs::remove_file(db).ok();
}

#[test]
fn reconcile_interrupts_running_runs_and_draining_blocks_tick() {
    let (mut svc, db) = service();
    let def = svc.define(request(), 1_000).unwrap();
    svc.authorize(&def.id, "operator", 1_000).unwrap();
    // Simulate a crashed daemon: a RUNNING run left behind.
    let crashed = background::model::RoutineRun::start(
        background::mint::mint_run_id(1_500, 42),
        def.id.clone(),
        1_500,
    )
    .unwrap();
    {
        use background::port::RoutineStorePort;
        svc.store_mut().start_run(&crashed).unwrap();
        let future = background::model::RoutineRun::start(
            background::mint::mint_run_id(1_600, 43),
            def.id.clone(),
            2_500,
        )
        .unwrap();
        svc.store_mut().start_run(&future).unwrap();
    }
    assert_eq!(crashed.status, RunStatus::Running);
    let interrupted = svc.reconcile(2_000).unwrap();
    assert_eq!(interrupted.len(), 2);
    assert!(interrupted.iter().all(|run| {
        run.status == RunStatus::Interrupted && run.finished_at == Some(2_000.max(run.started_at))
    }));
    svc.begin_drain();
    assert!(matches!(
        svc.tick(9_999, "evidence:tick"),
        Err(BackgroundError::Draining(_))
    ));
    std::fs::remove_file(db).ok();
}

#[test]
fn fixtures_are_usable() {
    let _ = fixtures::definition(1);
}

#[test]
fn rejected_blocked_attempt_leaves_schedule_and_history_unchanged() {
    let (mut svc, db) = service();
    let def = svc.define(request(), 1_000).unwrap();
    svc.authorize(&def.id, "operator", 1_000).unwrap();
    let before = svc.get(&def.id).unwrap();
    let raw = rusqlite::Connection::open(&db).unwrap();
    raw.execute_batch(
        "CREATE TRIGGER reject_terminal_run BEFORE INSERT ON routine_runs
         WHEN NEW.status = 'BLOCKED'
         BEGIN SELECT RAISE(ABORT, 'blocked run write failed'); END;
         CREATE TRIGGER reject_terminal_update BEFORE UPDATE ON routine_runs
         WHEN NEW.status = 'BLOCKED'
         BEGIN SELECT RAISE(ABORT, 'blocked run write failed'); END;",
    )
    .unwrap();
    assert!(matches!(
        svc.tick(2_000, "evidence:tick"),
        Err(BackgroundError::BackendFailure { detail })
            if detail.contains("blocked run write failed")
    ));
    drop(svc);
    let mut svc = BackgroundService::new(SqliteStore::open(&db).unwrap());
    assert_eq!(svc.get(&def.id).unwrap(), before);
    assert!(svc.list_runs(&def.id).unwrap().is_empty());
    raw.execute_batch("DROP TRIGGER reject_terminal_run; DROP TRIGGER reject_terminal_update;")
        .unwrap();
    let runs = svc.tick(2_000, "evidence:tick").unwrap();
    assert_eq!(svc.list_runs(&def.id).unwrap(), runs);
    assert_eq!(runs[0].status, RunStatus::Blocked);
    assert_eq!(svc.get(&def.id).unwrap().next_run_at, 3_602_000);
    drop(raw);
    drop(svc);
    std::fs::remove_file(db).unwrap();
}

#[test]
fn unchanged_scheduled_blockage_is_not_repeated_after_restart() {
    let (mut svc, db) = service();
    let def = svc.define(request(), 1_000).unwrap();
    svc.authorize(&def.id, "operator", 1_000).unwrap();
    assert_eq!(svc.tick(2_000, "e").unwrap().len(), 1);
    drop(svc);
    let mut svc = BackgroundService::new(SqliteStore::open(&db).unwrap());
    for interval in 1..=100 {
        assert!(svc
            .tick(2_000 + interval * 3_600_000, "e")
            .unwrap()
            .is_empty());
    }
    assert_eq!(svc.list_runs(&def.id).unwrap().len(), 1);
    assert_eq!(svc.get(&def.id).unwrap().runs_completed, 0);
    assert_eq!(
        svc.tick_blocked(400_000_000, "user_presence_required")
            .unwrap()
            .len(),
        1
    );
    assert!(svc
        .tick_blocked(404_000_000, "user_presence_required")
        .unwrap()
        .is_empty());
    svc.run_now(&def.id, 408_000_000, "e").unwrap();
    assert_eq!(svc.list_runs(&def.id).unwrap().len(), 3);
    assert!(svc.tick_blocked(408_000_001, "changed").unwrap().is_empty());
    drop(svc);
    let mut svc = BackgroundService::new(SqliteStore::open(&db).unwrap());
    assert!(svc.tick(412_000_000, "e").unwrap().is_empty());
    assert_eq!(svc.get(&def.id).unwrap().next_run_at, 415_600_000);
    assert!(svc.tick_blocked(412_000_001, "changed").unwrap().is_empty());
    assert_eq!(svc.tick_blocked(415_600_000, "changed").unwrap().len(), 1);
    assert_eq!(svc.list_runs(&def.id).unwrap().len(), 4);
    drop(svc);
    std::fs::remove_file(db).unwrap();
}
