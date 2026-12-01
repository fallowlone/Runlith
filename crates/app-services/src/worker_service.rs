//! Trusted remote-worker composition (TASK-0201, ADR-0046).
//! Enrollment, signed-challenge claim/complete, revocation. A result
//! is accepted only from the claiming device with a fresh, unused,
//! correctly signed challenge (W-2..W-4, W-8).
use crate::{Clock, SystemClock};
use worker::mint::{mint_challenge_id, mint_device_id, mint_job_id};
use worker::model::{
    verify_challenge, CapabilityScope, Challenge, ChallengeAction, ChallengeId, DeviceId,
    DeviceRecord, JobId, WorkerError, WorkerJob, CHALLENGE_TTL_MS,
};
use worker::port::{JobTermination, JobTransition, WorkerStorePort};

#[derive(Debug)]
pub struct OfferRequest {
    pub objective: String,
    pub capability_scope: CapabilityScope,
    pub authorized_by: String,
}

pub struct WorkerService<S> {
    store: S,
}

fn identity_entropy() -> Result<u128, WorkerError> {
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes).map_err(|error| WorkerError::BackendFailure {
        detail: format!("worker identity entropy unavailable: {error}"),
    })?;
    Ok(u128::from_le_bytes(bytes))
}

impl<S: WorkerStorePort> WorkerService<S> {
    pub fn new(store: S) -> Self {
        Self { store }
    }

    pub fn store(&self) -> &S {
        &self.store
    }

    pub fn store_mut(&mut self) -> &mut S {
        &mut self.store
    }

    pub fn enroll(
        &mut self,
        name: &str,
        public_key: &[u8; 32],
        enrolled_by: &str,
        now: u64,
    ) -> Result<DeviceRecord, WorkerError> {
        let device = DeviceRecord::enroll(
            mint_device_id(now, identity_entropy()?),
            name,
            public_key,
            enrolled_by,
            now,
        )?;
        self.store.enroll_device(&device)?;
        Ok(device)
    }

    pub fn get_device(&self, id: &DeviceId) -> Result<DeviceRecord, WorkerError> {
        self.store
            .load_device(id)?
            .ok_or_else(|| WorkerError::NotFound(id.to_string()))
    }

    pub fn revoke(&mut self, id: &DeviceId) -> Result<DeviceRecord, WorkerError> {
        self.store.revoke_device(id, SystemClock.now_millis())
    }

    pub fn list_devices(&self) -> Result<Vec<DeviceRecord>, WorkerError> {
        self.store.list_devices()
    }

    pub fn offer(&mut self, request: OfferRequest, now: u64) -> Result<WorkerJob, WorkerError> {
        let job = WorkerJob::offer(
            mint_job_id(now, identity_entropy()?),
            request.objective,
            request.capability_scope,
            request.authorized_by,
            now,
        )?;
        self.store.offer_job(&job)?;
        Ok(job)
    }

    pub fn get_job(&self, id: &JobId) -> Result<WorkerJob, WorkerError> {
        self.store
            .load_job(id)?
            .ok_or_else(|| WorkerError::NotFound(id.to_string()))
    }

    pub fn list_jobs(&self) -> Result<Vec<WorkerJob>, WorkerError> {
        self.store.list_jobs()
    }

    pub fn terminate_job(
        &mut self,
        id: &JobId,
        outcome: JobTermination,
    ) -> Result<WorkerJob, WorkerError> {
        self.store
            .terminate_job(id, outcome, SystemClock.now_millis())
    }

    /// Issues a single-use challenge for an ENROLLED device (W-2).
    pub fn issue_challenge(
        &mut self,
        device_id: &DeviceId,
        job_id: &JobId,
        now: u64,
    ) -> Result<Challenge, WorkerError> {
        let device = self.get_device(device_id)?;
        if !device.is_enrolled() {
            return Err(WorkerError::Revoked(device_id.to_string()));
        }
        self.get_job(job_id)?;
        let mut nonce = [0; 32];
        getrandom::fill(&mut nonce).map_err(|error| WorkerError::BackendFailure {
            detail: format!("worker challenge entropy unavailable: {error}"),
        })?;
        let challenge = Challenge::issue(
            mint_challenge_id(now, identity_entropy()?),
            device_id.clone(),
            job_id.clone(),
            nonce,
            now,
        );
        self.store.put_challenge(&challenge)?;
        Ok(challenge)
    }

    /// Verifies and consumes a challenge: device/job binding, unused,
    /// enrolled, signature valid. Any failure refuses without consuming
    /// except a validly signed use, which consumes exactly once.
    fn verify_and_consume(
        &mut self,
        job_id: &JobId,
        device_id: &DeviceId,
        challenge_id: &ChallengeId,
        signature: &[u8; 64],
        action: ChallengeAction<'_>,
        now: u64,
    ) -> Result<(), WorkerError> {
        let challenge = self
            .store
            .load_challenge(challenge_id)?
            .ok_or_else(|| WorkerError::NotFound(challenge_id.to_string()))?;
        if challenge.device_id != *device_id || challenge.job_id != *job_id {
            return Err(WorkerError::BadSignature(
                "challenge binding mismatch".to_owned(),
            ));
        }
        if challenge.used {
            return Err(WorkerError::ChallengeUsed(challenge_id.to_string()));
        }
        if now
            .checked_sub(challenge.created_at)
            .is_none_or(|age| age >= CHALLENGE_TTL_MS)
        {
            return Err(WorkerError::ChallengeExpired(challenge_id.to_string()));
        }
        let device = self.get_device(device_id)?;
        if !device.is_enrolled() {
            return Err(WorkerError::Revoked(device_id.to_string()));
        }
        if !verify_challenge(&device, &challenge, action, signature) {
            return Err(WorkerError::BadSignature(device_id.to_string()));
        }
        self.store.consume_challenge(challenge_id)
    }

    /// CLAIM with signed challenge (W-5, W-7).
    pub fn claim(
        &mut self,
        job_id: &JobId,
        device_id: &DeviceId,
        challenge_id: &ChallengeId,
        signature: &[u8; 64],
        now: u64,
    ) -> Result<WorkerJob, WorkerError> {
        self.verify_and_consume(
            job_id,
            device_id,
            challenge_id,
            signature,
            ChallengeAction::Claim,
            now,
        )?;
        self.store
            .transition_job(job_id, device_id, JobTransition::Claim)
    }

    /// COMPLETE with a fresh signed challenge; only the claimant (W-8).
    pub fn complete(
        &mut self,
        job_id: &JobId,
        device_id: &DeviceId,
        challenge_id: &ChallengeId,
        signature: &[u8; 64],
        evidence: &str,
        now: u64,
    ) -> Result<WorkerJob, WorkerError> {
        self.verify_and_consume(
            job_id,
            device_id,
            challenge_id,
            signature,
            ChallengeAction::Complete { evidence },
            now,
        )?;
        self.store
            .transition_job(job_id, device_id, JobTransition::Complete { evidence, now })
    }
}
