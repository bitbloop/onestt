//! Which timeout a worker's answer is read under: the worker's own bound, or the looser
//! one a `*_within` call carries to the read.
//!
//! Milliseconds stand in for `DEFAULT_WORKER_READ_TIMEOUT`: the worker's own bound is
//! `TIGHT` and the mock answers `LATE_MS` late. `ManagedWorker` spawns under the default,
//! which a test cannot shorten, so its test states `TIGHT` itself.

use std::time::Duration;

use serde_json::json;
use worker_core::{ManagedWorker, WorkerError};

mod common;
use common::{env_mock, env_worker};

const TIGHT: Duration = Duration::from_millis(200);
const LATE_MS: u64 = 700;

/// The control: the generic bound is what an ordinary read is decided by, and this
/// answer is too slow for it.
#[tokio::test]
async fn an_answer_past_the_generic_bound_is_a_timeout() {
    let mut w = env_worker(TIGHT).await;
    w.send(&json!({"type": "slow", "ms": LATE_MS})).await.unwrap();
    let err = w.read_until_done().await.unwrap_err();
    w.kill().await;
    assert!(
        matches!(err, WorkerError::Timeout),
        "expected the generic bound to fire, got {err:?}"
    );
}

/// The same worker, the same slow answer, read under a bound the caller states: it
/// arrives.
#[tokio::test]
async fn an_answer_read_under_the_callers_looser_bound_arrives() {
    let mut w = env_worker(TIGHT).await;
    w.send(&json!({"type": "slow", "ms": LATE_MS})).await.unwrap();
    let responses = w
        .read_until_done_within(Duration::from_secs(5))
        .await
        .expect("a looser bound must reach the read, not sit under the generic one");
    w.kill().await;
    assert_eq!(responses.len(), 1);
    assert_eq!(responses[0]["slept_ms"], LATE_MS);
}

/// The looser bound applies to that one read: the next ordinary read is back on the
/// worker's own bound.
#[tokio::test]
async fn the_looser_bound_does_not_stick_to_the_worker() {
    let mut w = env_worker(TIGHT).await;
    w.send(&json!({"type": "slow", "ms": LATE_MS})).await.unwrap();
    w.read_until_done_within(Duration::from_secs(5)).await.unwrap();

    w.send(&json!({"type": "slow", "ms": LATE_MS})).await.unwrap();
    let err = w.read_until_done().await.unwrap_err();
    w.kill().await;
    assert!(
        matches!(err, WorkerError::Timeout),
        "the stated bound leaked into the next read: {err:?}"
    );
}

/// A managed request reads under the bound it states, the retry included: past a tight
/// one the slow answer is a timeout, though the default would have let it arrive, and
/// under a loose one it arrives. Two workers, because the first is left with a late
/// answer on its pipe.
#[tokio::test]
async fn a_managed_request_reads_under_the_bound_it_states() {
    let slow = json!({"type": "slow", "ms": LATE_MS});

    let mut tight = ManagedWorker::new("test_tight", "python", &env_mock(), vec![]);
    let err = tight.request_within(&slow, TIGHT).await.unwrap_err();
    tight.shutdown().await;
    assert!(
        matches!(err, WorkerError::Timeout),
        "the stated bound did not reach the read: {err:?}"
    );

    let mut loose = ManagedWorker::new("test_loose", "python", &env_mock(), vec![]);
    let responses = loose
        .request_within(&slow, Duration::from_secs(5))
        .await
        .expect("an answer inside the stated bound arrives");
    loose.shutdown().await;
    assert_eq!(responses.len(), 1);
    assert_eq!(responses[0]["slept_ms"], LATE_MS);
}
