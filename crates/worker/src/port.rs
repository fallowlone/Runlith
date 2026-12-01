//! Durable worker seam: devices, jobs, challenges behind a port.
use crate::model::{Challenge, ChallengeId, DeviceId, DeviceRecord, JobId, WorkerError, WorkerJob};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum JobTermination {
    Failed,
    Blocked,
}

impl JobTermination {
    pub fn apply(self, job: &mut WorkerJob, now: u64) -> Result<(), WorkerError> {
        match self {
            Self::Failed => job.fail(now),
            Self::Blocked => job.block(now),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Failed => "FAILED",
            Self::Blocked => "BLOCKED",
        }
    }
}

pub enum JobTransition<'a> {
    Claim,
    Complete { evidence: &'a str, now: u64 },
}

impl JobTransition<'_> {
    pub fn apply(self, job: &mut WorkerJob, device: &DeviceRecord) -> Result<(), WorkerError> {
        if !device.is_enrolled() {
            return Err(WorkerError::Revoked(device.id.to_string()));
        }
        match self {
            Self::Claim => job.claim(device),
            Self::Complete { evidence, now } => {
                if job.claimed_by.as_ref() != Some(&device.id) {
                    return Err(WorkerError::Unauthorized(format!(
                        "job {} claimed by another device",
                        job.id
                    )));
                }
                job.complete(evidence, now)
            }
        }
    }
}

pub trait WorkerStorePort {
    fn enroll_device(&mut self, device: &DeviceRecord) -> Result<(), WorkerError>;
    fn load_device(&self, id: &DeviceId) -> Result<Option<DeviceRecord>, WorkerError>;
    /// Revoke and block any outstanding claims in one durable operation.
    fn revoke_device(&mut self, id: &DeviceId, now: u64) -> Result<DeviceRecord, WorkerError>;
    fn list_devices(&self) -> Result<Vec<DeviceRecord>, WorkerError>;
    fn offer_job(&mut self, job: &WorkerJob) -> Result<(), WorkerError>;
    fn load_job(&self, id: &JobId) -> Result<Option<WorkerJob>, WorkerError>;
    /// Apply to the current job and enrolled device under the same write lock.
    fn transition_job(
        &mut self,
        id: &JobId,
        device: &DeviceId,
        transition: JobTransition<'_>,
    ) -> Result<WorkerJob, WorkerError>;
    fn list_jobs(&self) -> Result<Vec<WorkerJob>, WorkerError>;
    /// Conclude an outstanding claim without manufacturing success evidence.
    fn terminate_job(
        &mut self,
        id: &JobId,
        outcome: JobTermination,
        now: u64,
    ) -> Result<WorkerJob, WorkerError>;
    fn put_challenge(&mut self, challenge: &Challenge) -> Result<(), WorkerError>;
    fn load_challenge(&self, id: &ChallengeId) -> Result<Option<Challenge>, WorkerError>;
    fn consume_challenge(&mut self, id: &ChallengeId) -> Result<(), WorkerError>;
}
