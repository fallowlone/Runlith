use worker::mint::{mint_challenge_id, mint_device_id, mint_job_id};
use worker::model::{
    sign_challenge, verify_challenge, CapabilityScope, Challenge, ChallengeAction, DeviceRecord,
    JobStatus, WorkerError, WorkerJob,
};

fn keypair(seed: u8) -> ([u8; 32], [u8; 32]) {
    worker::model::keypair_from_secret(&[seed; 32]).unwrap()
}

#[test]
fn enrollment_refuses_weak_public_keys() {
    let error = DeviceRecord::enroll(
        mint_device_id(1_000, 1),
        "worker",
        &[0; 32],
        "operator",
        1_000,
    )
    .unwrap_err();
    assert!(matches!(error, WorkerError::InvalidInput(_)));
}

#[test]
fn device_fingerprint_binds_public_key() {
    let (_, public) = keypair(7);
    let device = DeviceRecord::enroll(
        mint_device_id(1_000, 1),
        "mac-mini",
        &public,
        "operator",
        1_000,
    )
    .unwrap();
    assert_eq!(device.fingerprint, worker::model::fingerprint(&public));
    assert!(device.is_enrolled());
    let other =
        DeviceRecord::enroll(mint_device_id(1_000, 2), "x", &[9u8; 32], "operator", 1_000).unwrap();
    assert_ne!(device.fingerprint, other.fingerprint);
}

#[test]
fn signed_challenge_verifies_only_for_enrolled_key() {
    let (secret, public) = keypair(3);
    let device =
        DeviceRecord::enroll(mint_device_id(1_000, 1), "w", &public, "operator", 1_000).unwrap();
    let job = WorkerJob::offer(
        mint_job_id(1_000, 1),
        "build",
        CapabilityScope::Execution,
        "operator",
        1_000,
    )
    .unwrap();
    let challenge = Challenge::issue(
        mint_challenge_id(1_000, 1),
        device.id.clone(),
        job.id.clone(),
        [42; 32],
        1_000,
    );
    let action = ChallengeAction::Claim;
    let signature = sign_challenge(&secret, &challenge, action).unwrap();
    assert!(verify_challenge(&device, &challenge, action, &signature));
    // Wrong key signature refuses.
    let (bad_secret, _) = keypair(9);
    let bad = sign_challenge(&bad_secret, &challenge, action).unwrap();
    assert!(!verify_challenge(&device, &challenge, action, &bad));
    // Signature for another job refuses.
    let job2 = WorkerJob::offer(
        mint_job_id(1_000, 2),
        "build2",
        CapabilityScope::Execution,
        "operator",
        1_000,
    )
    .unwrap();
    let other_job = Challenge {
        job_id: job2.id,
        ..challenge
    };
    assert!(!verify_challenge(&device, &other_job, action, &signature));
}

#[test]
fn job_lifecycle_single_claim_and_revocation() {
    let (_, public) = keypair(5);
    let mut device =
        DeviceRecord::enroll(mint_device_id(1_000, 1), "w", &public, "operator", 1_000).unwrap();
    let mut job = WorkerJob::offer(
        mint_job_id(1_000, 1),
        "work",
        CapabilityScope::ReadOnly,
        "operator",
        1_000,
    )
    .unwrap();
    assert_eq!(job.status, JobStatus::Offered);
    job.claim(&device).unwrap();
    assert_eq!(job.status, JobStatus::Claimed);
    // Second claim refuses (W-7).
    assert!(job.claim(&device).is_err());
    job.complete("evidence:done", 2_000).unwrap();
    assert_eq!(job.status, JobStatus::Completed);
    // Revoked device cannot claim new work (W-10).
    device.revoke().unwrap();
    let mut job2 = WorkerJob::offer(
        mint_job_id(1_000, 2),
        "work2",
        CapabilityScope::ReadOnly,
        "operator",
        1_000,
    )
    .unwrap();
    assert!(matches!(job2.claim(&device), Err(WorkerError::Revoked(_))));
}

#[test]
fn rejected_job_completion_leaves_the_offer_unchanged() {
    let mut job = WorkerJob::offer(
        mint_job_id(1_000, 1),
        "work",
        CapabilityScope::ReadOnly,
        "operator",
        1_000,
    )
    .unwrap();
    let offered = job.clone();

    assert!(job.complete("evidence:done", 2_000).is_err());
    assert_eq!(job, offered);
}

#[test]
fn unauthorized_job_never_offers_and_wire_roundtrip() {
    assert!(WorkerJob::offer(
        mint_job_id(1_000, 1),
        "w",
        CapabilityScope::ReadOnly,
        "",
        1_000
    )
    .is_err());
    assert_eq!(
        CapabilityScope::parse("EXECUTION").unwrap(),
        CapabilityScope::Execution
    );
    assert!(CapabilityScope::parse("ROOT").is_err());
    assert_eq!(JobStatus::parse("CLAIMED").unwrap(), JobStatus::Claimed);
}
