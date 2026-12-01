use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use worker::model::{
    Challenge, ChallengeId, DeviceId, DeviceRecord, JobId, WorkerError, WorkerJob,
};
use worker::port::{JobTermination, JobTransition, WorkerStorePort};
use worker_contract::run_worker_store_contract;

#[derive(Default)]
struct Inner {
    devices: BTreeMap<DeviceId, DeviceRecord>,
    jobs: BTreeMap<JobId, WorkerJob>,
    challenges: BTreeMap<ChallengeId, Challenge>,
}
#[derive(Default, Clone)]
struct InMemory {
    inner: Arc<Mutex<Inner>>,
}

impl WorkerStorePort for InMemory {
    fn enroll_device(&mut self, d: &DeviceRecord) -> Result<(), WorkerError> {
        d.revalidate()?;
        let mut g = self.inner.lock().unwrap();
        match g.devices.get(&d.id) {
            Some(e) if e == d => Ok(()),
            Some(_) => Err(WorkerError::Conflict(d.id.to_string())),
            None => {
                g.devices.insert(d.id.clone(), d.clone());
                Ok(())
            }
        }
    }
    fn load_device(&self, id: &DeviceId) -> Result<Option<DeviceRecord>, WorkerError> {
        Ok(self.inner.lock().unwrap().devices.get(id).cloned())
    }
    fn revoke_device(&mut self, id: &DeviceId, now: u64) -> Result<DeviceRecord, WorkerError> {
        let mut g = self.inner.lock().unwrap();
        let mut device = g
            .devices
            .get(id)
            .cloned()
            .ok_or_else(|| WorkerError::NotFound(id.to_string()))?;
        let mut blocked = false;
        for job in g.jobs.values_mut().filter(|job| {
            job.status == worker::model::JobStatus::Claimed && job.claimed_by.as_ref() == Some(id)
        }) {
            job.block(now.max(job.created_at))?;
            blocked = true;
        }
        if device.is_enrolled() || !blocked {
            device.revoke()?;
            g.devices.insert(id.clone(), device.clone());
        }
        Ok(device)
    }
    fn list_devices(&self) -> Result<Vec<DeviceRecord>, WorkerError> {
        Ok(self
            .inner
            .lock()
            .unwrap()
            .devices
            .values()
            .cloned()
            .collect())
    }
    fn offer_job(&mut self, j: &WorkerJob) -> Result<(), WorkerError> {
        j.revalidate()?;
        let mut g = self.inner.lock().unwrap();
        match g.jobs.get(&j.id) {
            Some(e) if e == j => Ok(()),
            Some(_) => Err(WorkerError::Conflict(j.id.to_string())),
            None => {
                g.jobs.insert(j.id.clone(), j.clone());
                Ok(())
            }
        }
    }
    fn load_job(&self, id: &JobId) -> Result<Option<WorkerJob>, WorkerError> {
        Ok(self.inner.lock().unwrap().jobs.get(id).cloned())
    }
    fn transition_job(
        &mut self,
        id: &JobId,
        device_id: &DeviceId,
        transition: JobTransition<'_>,
    ) -> Result<WorkerJob, WorkerError> {
        let mut g = self.inner.lock().unwrap();
        let device = g
            .devices
            .get(device_id)
            .cloned()
            .ok_or_else(|| WorkerError::NotFound(device_id.to_string()))?;
        let job = g
            .jobs
            .get_mut(id)
            .ok_or_else(|| WorkerError::NotFound(id.to_string()))?;
        transition.apply(job, &device)?;
        Ok(job.clone())
    }
    fn terminate_job(
        &mut self,
        id: &JobId,
        outcome: JobTermination,
        now: u64,
    ) -> Result<WorkerJob, WorkerError> {
        let mut inner = self.inner.lock().unwrap();
        let job = inner
            .jobs
            .get_mut(id)
            .ok_or_else(|| WorkerError::NotFound(id.to_string()))?;
        outcome.apply(job, now.max(job.created_at))?;
        Ok(job.clone())
    }
    fn list_jobs(&self) -> Result<Vec<WorkerJob>, WorkerError> {
        Ok(self.inner.lock().unwrap().jobs.values().cloned().collect())
    }
    fn put_challenge(&mut self, c: &Challenge) -> Result<(), WorkerError> {
        let mut g = self.inner.lock().unwrap();
        if g.challenges.contains_key(&c.id) {
            return Err(WorkerError::Conflict(c.id.to_string()));
        }
        g.challenges.insert(c.id.clone(), c.clone());
        Ok(())
    }
    fn load_challenge(&self, id: &ChallengeId) -> Result<Option<Challenge>, WorkerError> {
        Ok(self.inner.lock().unwrap().challenges.get(id).cloned())
    }
    fn consume_challenge(&mut self, id: &ChallengeId) -> Result<(), WorkerError> {
        self.inner
            .lock()
            .unwrap()
            .challenges
            .get_mut(id)
            .ok_or_else(|| WorkerError::NotFound(id.to_string()))?
            .consume()
    }
}

#[test]
fn in_memory_store_satisfies_worker_contract() {
    let mut store = InMemory::default();
    let reopened = store.clone();
    run_worker_store_contract(&mut store, move || reopened.clone());
}
