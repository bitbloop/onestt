//! One managed worker: started, restarted after a crash, and a failed request retried
//! once.

use std::time::Duration;
use tracing::{info, warn, error};

use crate::error::WorkerError;
use crate::worker::{PROTOCOL, PythonWorker};

const MAX_RESTART_ATTEMPTS: u32 = 3;
const RESTART_BACKOFF_BASE_MS: u64 = 500;

/// Manages a single worker with auto-restart on crash.
pub struct ManagedWorker {
    worker: Option<PythonWorker>,
    python_exe: String,
    script_path: String,
    restart_count: u32,
    name: String,
    /// The worker's whole environment, `PYTHONPATH` included. A restart states it again,
    /// so a respawned worker imports what the first did.
    envs: Vec<(String, String)>,
}

impl ManagedWorker {
    pub fn new(name: &str, python_exe: &str, script_path: &str, envs: Vec<(String, String)>) -> Self {
        Self {
            worker: None,
            python_exe: python_exe.to_string(),
            script_path: script_path.to_string(),
            restart_count: 0,
            name: name.to_string(),
            envs,
        }
    }

    /// Spawn the worker and read its `hello`, here because [`PythonWorker::spawn`] is
    /// synchronous and a read is not. A worker refused at the handshake is killed and not
    /// stored.
    pub async fn start(&mut self) -> Result<(), WorkerError> {
        let env_refs: Vec<(&str, &str)> = self.envs.iter()
            .map(|(k, v)| (k.as_str(), v.as_str())).collect();
        let mut worker = match PythonWorker::spawn(&self.python_exe, &self.script_path, &env_refs) {
            Ok(w) => w,
            Err(e) => {
                error!("[{}] Worker failed to start: {}", self.name, e);
                return Err(e);
            }
        };
        match worker.hello().await {
            Ok(declared) => {
                // `hello` refused any other version, so both sides speak `PROTOCOL`.
                info!("[{}] Worker started: {} (hello: worker={} protocol={})",
                      self.name, self.script_path, declared, PROTOCOL);
                self.worker = Some(worker);
                self.restart_count = 0;
                Ok(())
            }
            Err(e) => {
                error!("[{}] Worker refused at the handshake: {}", self.name, e);
                worker.kill().await;
                self.worker = None;
                Err(e)
            }
        }
    }

    /// Get a mutable reference to the worker, restarting if dead.
    pub async fn get_worker(&mut self) -> Result<&mut PythonWorker, WorkerError> {
        let needs_restart = match &mut self.worker {
            Some(w) => !w.is_alive(),
            None => true,
        };

        if needs_restart {
            self.restart().await?;
        }

        self.worker.as_mut().ok_or_else(|| {
            WorkerError::Crashed("no worker available".into())
        })
    }

    /// Restart the worker with exponential backoff.
    async fn restart(&mut self) -> Result<(), WorkerError> {
        if self.restart_count >= MAX_RESTART_ATTEMPTS {
            return Err(WorkerError::Crashed(format!(
                "[{}] max restart attempts ({}) exceeded",
                self.name, MAX_RESTART_ATTEMPTS
            )));
        }

        if let Some(ref mut w) = self.worker {
            w.kill().await;
        }
        self.worker = None;

        if self.restart_count > 0 {
            let delay = RESTART_BACKOFF_BASE_MS * 2u64.pow(self.restart_count - 1);
            warn!("[{}] Restarting worker (attempt {}/{}), backoff {}ms",
                  self.name, self.restart_count + 1, MAX_RESTART_ATTEMPTS, delay);
            tokio::time::sleep(Duration::from_millis(delay)).await;
        }

        self.restart_count += 1;
        self.start().await
    }

    /// Send request and read until done, with one retry on crash.
    pub async fn request(&mut self, req: &serde_json::Value) -> Result<Vec<serde_json::Value>, WorkerError> {
        self.request_bounded(req, None).await
    }

    /// As [`ManagedWorker::request`], with every line of the request and its retry read
    /// under `read_timeout`: for an answer slower than
    /// [`crate::DEFAULT_WORKER_READ_TIMEOUT`], which no wrapper can loosen
    /// ([`crate::PythonWorker::read_line_within`]). docs/history.md, section A first model
    /// download is read under its own bound (2026-11-07), is the case that needed it.
    pub async fn request_within(
        &mut self,
        req: &serde_json::Value,
        read_timeout: Duration,
    ) -> Result<Vec<serde_json::Value>, WorkerError> {
        self.request_bounded(req, Some(read_timeout)).await
    }

    /// `None` reads under the worker's own bound.
    async fn request_bounded(
        &mut self,
        req: &serde_json::Value,
        read_timeout: Option<Duration>,
    ) -> Result<Vec<serde_json::Value>, WorkerError> {
        let worker = self.get_worker().await?;
        worker.send(req).await?;
        match worker.read_until_done_within(read_timeout.unwrap_or(worker.read_timeout)).await {
            Ok(responses) => {
                self.restart_count = 0;
                Ok(responses)
            }
            Err(e) => {
                warn!("[{}] Request failed: {}, retrying...", self.name, e);
                self.restart().await?;
                let worker = self.worker.as_mut().ok_or_else(|| {
                    WorkerError::Crashed("no worker after restart".into())
                })?;
                worker.send(req).await?;
                let responses = worker
                    .read_until_done_within(read_timeout.unwrap_or(worker.read_timeout))
                    .await?;
                self.restart_count = 0;
                Ok(responses)
            }
        }
    }

    /// Get the active worker without restart logic, for a read in the middle of a stream:
    /// a worker restarted there would be a fresh process that never saw the request.
    pub fn active_worker(&mut self) -> Result<&mut PythonWorker, WorkerError> {
        self.worker.as_mut()
            .ok_or_else(|| WorkerError::Crashed("no active worker".into()))
    }

    /// Check if the worker process is currently alive (no restart attempt).
    pub fn is_running(&mut self) -> bool {
        match &mut self.worker {
            Some(w) => w.is_alive(),
            None => false,
        }
    }

    /// Kill the worker.
    pub async fn shutdown(&mut self) {
        if let Some(ref mut w) = self.worker {
            w.kill().await;
        }
        self.worker = None;
    }
}
