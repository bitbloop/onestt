//! A caller abandons a read mid-answer: `PythonWorker::read_line_cancellable` on the
//! worker `ManagedWorker::active_worker` hands out, the pair a streaming caller reads with.
//!
//! The mock answers `SLOW_MS` late and the flag goes up `RAISE_AFTER` into the wait, so
//! `Cancelled` back in under half the mock's delay is the flag, not the answer.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde_json::json;
use worker_core::{ManagedWorker, WorkerError};

mod common;
use common::{env_mock, env_worker};

const SLOW_MS: u64 = 2000;
const RAISE_AFTER: Duration = Duration::from_millis(100);
/// Longer than the mock's delay, so the worker's own bound cannot be what ends a read.
const PATIENT: Duration = Duration::from_millis(SLOW_MS * 5);
const TIGHT: Duration = Duration::from_millis(200);

#[tokio::test]
async fn a_raised_flag_ends_the_read_before_the_answer_arrives() {
    let mut w = env_worker(PATIENT).await;
    w.send(&json!({"type": "slow", "ms": SLOW_MS})).await.unwrap();

    let cancel = Arc::new(AtomicBool::new(false));
    let raiser = {
        let cancel = Arc::clone(&cancel);
        tokio::spawn(async move {
            tokio::time::sleep(RAISE_AFTER).await;
            cancel.store(true, Ordering::Relaxed);
        })
    };

    let began = Instant::now();
    let result = w.read_line_cancellable(&cancel).await;
    let took = began.elapsed();
    raiser.await.unwrap();
    w.kill().await;

    assert!(
        matches!(result, Err(WorkerError::Cancelled)),
        "expected the flag to end the read, got {result:?}"
    );
    assert!(
        took < Duration::from_millis(SLOW_MS / 2),
        "Cancelled took {took:?}, which is not the flag: the answer was {SLOW_MS}ms away"
    );
}

/// The slices are a way of looking at the flag, not a bound: an answer that takes several
/// of them arrives whole.
#[tokio::test]
async fn a_flag_never_raised_reads_the_answer() {
    let mut w = env_worker(PATIENT).await;
    let late_ms: u64 = 350; // several 100ms slices
    w.send(&json!({"type": "slow", "ms": late_ms})).await.unwrap();

    let cancel = AtomicBool::new(false);
    let line = w
        .read_line_cancellable(&cancel)
        .await
        .expect("an unraised flag must not end the read")
        .expect("the worker is alive and answers");
    w.kill().await;

    assert_eq!(line["type"], "done");
    assert_eq!(line["slept_ms"], late_ms);
}

/// Checking a flag does not lift the worker's own bound: an answer slower than it is
/// still a `Timeout`.
#[tokio::test]
async fn the_cancellable_read_still_ends_at_the_workers_own_bound() {
    let mut w = env_worker(TIGHT).await;
    w.send(&json!({"type": "slow", "ms": SLOW_MS})).await.unwrap();

    let cancel = AtomicBool::new(false);
    let result = w.read_line_cancellable(&cancel).await;
    w.kill().await;

    assert!(
        matches!(result, Err(WorkerError::Timeout)),
        "expected the worker's {TIGHT:?} bound to fire, got {result:?}"
    );
}

/// `active_worker` never starts one: before `start` and after `shutdown` there is nothing
/// to read from, and in between it is the process `start` heard from.
#[tokio::test]
async fn active_worker_is_the_started_worker_and_never_starts_one() {
    let mut m = ManagedWorker::new("test_active", "python", &env_mock(), vec![]);
    assert!(
        matches!(m.active_worker(), Err(WorkerError::Crashed(_))),
        "active_worker before start must not spawn a worker"
    );

    m.start().await.expect("the mock worker did not start — is python on PATH?");
    let w = m.active_worker().expect("a started worker is the active one");
    w.send(&json!({"type": "ping"})).await.unwrap();
    let line = w.read_line().await.unwrap().expect("the started worker answers");
    assert_eq!(line["type"], "done");

    m.shutdown().await;
    assert!(
        matches!(m.active_worker(), Err(WorkerError::Crashed(_))),
        "active_worker after shutdown must not restart the worker"
    );
}
