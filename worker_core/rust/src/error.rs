//! What can go wrong with a subprocess on a pipe, whatever the subprocess does.
//!
//! `Cancelled` is no fault: it is the caller's flag ending a
//! [`read_line_cancellable`](crate::PythonWorker::read_line_cancellable).

use thiserror::Error;

#[derive(Debug, Error)]
pub enum WorkerError {
    #[error("worker spawn failed: {0}")]
    Spawn(#[from] std::io::Error),

    #[error("worker crashed: {0}")]
    Crashed(String),

    #[error("worker protocol error: {0}")]
    Protocol(String),

    #[error("worker timeout")]
    Timeout,

    #[error("cancelled")]
    Cancelled,
}
