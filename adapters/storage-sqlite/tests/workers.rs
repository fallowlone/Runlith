//! SQLite worker seam contract run (TASK-0200).
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use storage_sqlite::SqliteStore;
use worker_contract::run_worker_store_contract;

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn fresh_db() -> PathBuf {
    let id = COUNTER.fetch_add(1, Ordering::SeqCst);
    std::env::temp_dir().join(format!(
        "runlith-workers-{}-{id}.sqlite",
        std::process::id()
    ))
}

#[test]
fn sqlite_satisfies_worker_contract() {
    let db = fresh_db();
    let mut store = SqliteStore::open(&db).unwrap();
    assert_eq!(
        store.schema_version().unwrap(),
        storage_sqlite::SUPPORTED_SCHEMA_VERSION
    );
    let path = db.clone();
    run_worker_store_contract(&mut store, || SqliteStore::open(&path).unwrap());
    drop(store);
    std::fs::remove_file(&db).ok();
}

#[test]
fn worker_transitions_use_current_state_across_connections() {
    use worker::mint::mint_challenge_id;
    use worker::model::{Challenge, JobStatus, WorkerError};
    use worker::port::{JobTransition, WorkerStorePort};
    use worker_contract::fixtures;

    let path = fresh_db();
    let mut first = SqliteStore::open(&path).unwrap();
    let mut second = SqliteStore::open(&path).unwrap();
    let (left, _) = fixtures::device(1, 7);
    let (right, _) = fixtures::device(2, 8);
    for device in [&left, &right] {
        first.enroll_device(device).unwrap();
    }
    let job = fixtures::job(1);
    first.offer_job(&job).unwrap();
    assert_eq!(second.load_job(&job.id).unwrap().unwrap(), job);
    let claimed = first
        .transition_job(&job.id, &left.id, JobTransition::Claim)
        .unwrap();
    assert!(matches!(
        second.transition_job(&job.id, &right.id, JobTransition::Claim),
        Err(WorkerError::AlreadyClaimed(_))
    ));
    assert_eq!(second.load_job(&job.id).unwrap().unwrap(), claimed);

    let challenge = Challenge::issue(
        mint_challenge_id(1_000, 1),
        left.id.clone(),
        job.id.clone(),
        [7; 32],
        1_100,
    );
    first.put_challenge(&challenge).unwrap();
    assert_eq!(
        second.load_challenge(&challenge.id).unwrap().unwrap(),
        challenge
    );
    first.consume_challenge(&challenge.id).unwrap();
    assert!(matches!(
        second.consume_challenge(&challenge.id),
        Err(WorkerError::ChallengeUsed(_))
    ));
    assert!(second.load_challenge(&challenge.id).unwrap().unwrap().used);

    second.revoke_device(&left.id, 1_500).unwrap();
    assert!(matches!(
        first.transition_job(
            &job.id,
            &left.id,
            JobTransition::Complete {
                evidence: "finished",
                now: 1_600
            }
        ),
        Err(WorkerError::Revoked(_))
    ));
    drop(first);
    drop(second);
    let reopened = SqliteStore::open(&path).unwrap();
    let blocked = reopened.load_job(&job.id).unwrap().unwrap();
    assert_eq!(blocked.status, JobStatus::Blocked);
    assert_eq!(blocked.claimed_by, Some(left.id));
    assert_eq!(blocked.finished_at, Some(1_500));
    assert!(blocked.evidence_ref.is_none());
    drop(reopened);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn repeat_revocation_retires_only_legacy_outstanding_claims() {
    use worker::model::{JobStatus, WorkerError};
    use worker::port::{JobTransition, WorkerStorePort};
    use worker_contract::fixtures;

    let path = fresh_db();
    let mut store = SqliteStore::open(&path).unwrap();
    let (device, _) = fixtures::device(1, 7);
    store.enroll_device(&device).unwrap();
    let finished = fixtures::job(1);
    let stranded = fixtures::job(2);
    let offered = fixtures::job(3);
    for job in [&finished, &stranded, &offered] {
        store.offer_job(job).unwrap();
    }
    for job in [&finished, &stranded] {
        store
            .transition_job(&job.id, &device.id, JobTransition::Claim)
            .unwrap();
    }
    let done = store
        .transition_job(
            &finished.id,
            &device.id,
            JobTransition::Complete {
                evidence: "recorded",
                now: 1_500,
            },
        )
        .unwrap();
    let old = rusqlite::Connection::open(&path).unwrap();
    old.execute(
        "UPDATE worker_devices SET state='REVOKED' WHERE device_id=?1",
        [device.id.as_str()],
    )
    .unwrap();
    drop(old);
    store.revoke_device(&device.id, 1_600).unwrap();
    assert_eq!(
        store.load_job(&stranded.id).unwrap().unwrap().status,
        JobStatus::Blocked
    );
    assert_eq!(store.load_job(&finished.id).unwrap().unwrap(), done);
    assert_eq!(store.load_job(&offered.id).unwrap().unwrap(), offered);
    assert!(matches!(
        store.revoke_device(&device.id, 1_700),
        Err(WorkerError::InvalidInput(_))
    ));
    drop(store);
    std::fs::remove_file(path).unwrap();
}
