//! `worker_core`: the Python-subprocess layer, with no domain in it.
//!
//! [`PythonWorker`] is one worker on a JSON-lines pipe, its [`hello`](PythonWorker::hello)
//! handshake included. [`ManagedWorker`] adds restart-on-crash and runs the handshake on
//! every spawn. [`WorkerError`] is what both return. The wire is `docs/protocol.md`,
//! section The worker pipe.
//!
//! A peer of the domain crates: nothing here may depend on `stt_core`, `audio_core` or any
//! consumer, and a domain crate spawns a worker through this crate, never through another
//! domain crate.
//!
//! No filesystem layout is stated here. The caller states the worker's environment,
//! `PYTHONPATH` included, and `spawn` passes it through.

pub mod error;
pub mod pool;
pub mod worker;

pub use error::WorkerError;
pub use pool::ManagedWorker;
pub use worker::{DEFAULT_WORKER_READ_TIMEOUT, PROTOCOL, PythonWorker};
