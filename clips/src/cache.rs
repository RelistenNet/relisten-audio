//! One job per destination on this replica. The filesystem lock protects the
//! same destination across replicas. Only the creator runs the supplied future.
use crate::{
    CACHE,
    error::{Failure, Result},
};
use axum::http::StatusCode;
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs::File,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
use tokio::{sync::broadcast, task::spawn_blocking};

#[derive(Clone, Copy)]
pub enum FileStatus {
    Present,
    Created,
    Waited,
}

type Outcome = Result<FileStatus>;
type Pending = HashMap<PathBuf, broadcast::Sender<Outcome>>;

pub struct FileJobs {
    stage: &'static str,
    pending: Mutex<Pending>,
}

impl FileJobs {
    pub fn new(stage: &'static str) -> Arc<Self> {
        Arc::new(Self {
            stage,
            pending: Mutex::default(),
        })
    }

    pub async fn ensure(
        self: &Arc<Self>,
        path: &Path,
        create: impl Future<Output = Result<()>> + Send + 'static,
    ) -> Outcome {
        if tokio::fs::try_exists(path).await? {
            return Ok(FileStatus::Present);
        }
        let (mut result, joined) = self.subscribe(path, create);
        let status = result
            .recv()
            .await
            .map_err(|_| Failure::new(StatusCode::INTERNAL_SERVER_ERROR, "lost_job"))??;
        Ok(if joined { FileStatus::Waited } else { status })
    }

    // Register before spawning. A disconnect drops only that caller's receiver.
    fn subscribe(
        self: &Arc<Self>,
        path: &Path,
        create: impl Future<Output = Result<()>> + Send + 'static,
    ) -> (broadcast::Receiver<Outcome>, bool) {
        let mut jobs = self.pending.lock().expect("job registry poisoned");
        if let Some(job) = jobs.get(path) {
            return (job.subscribe(), true);
        }
        let (sender, receiver) = broadcast::channel(1);
        jobs.insert(path.to_owned(), sender.clone());
        let pool = self.clone();
        let path = path.to_owned();
        tokio::spawn(async move {
            let outcome = pool.produce(&path, create).await;
            pool.pending
                .lock()
                .expect("job registry poisoned")
                .remove(&path);
            let _ = sender.send(outcome);
        });
        (receiver, false)
    }

    async fn produce(
        &self,
        path: &Path,
        create: impl Future<Output = Result<()>> + Send + 'static,
    ) -> Outcome {
        let stage = self.stage;
        let target = path.to_owned();
        let _lock = spawn_blocking(move || lock_file(stage, &target)).await??;
        if tokio::fs::try_exists(path).await? {
            return Ok(FileStatus::Waited);
        }
        create.await?;
        Ok(FileStatus::Created)
    }
}

// Fixed stripes bound the lock files outside the host's eviction scan. A source
// and a clip never share a stripe, so a download cannot block an unrelated render.
fn lock_file(stage: &str, path: &Path) -> std::io::Result<File> {
    let hash = format!("{:x}", Sha256::digest(path.as_os_str().as_encoded_bytes()));
    let lock = File::options()
        .create(true)
        .append(true)
        .open(format!("{CACHE}/locks/{stage}-{}.lock", &hash[..3]))?;
    lock.lock()?;
    Ok(lock)
}
