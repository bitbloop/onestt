//! `ManagedWorker` recovery: a worker that dies mid-request is respawned and the request
//! retried once, after which the retry's error is the caller's; a worker that cannot be
//! started is given up on after a fixed number of starts.
//!
//! The mocks import only the standard library, so these need no `PYTHONPATH`.

use serde_json::json;
use worker_core::{ManagedWorker, WorkerError};

mod common;
use common::{env_mock, mock_script};

fn crash_mock() -> String {
    mock_script("mock_worker_crash.py")
}

/// `CRASH_AFTER` reaches the worker as an environment entry rather than through this
/// process's own environment, which every test in this binary shares.
fn envs(crash_after: u32) -> Vec<(String, String)> {
    vec![("CRASH_AFTER".into(), crash_after.to_string())]
}

#[tokio::test]
async fn a_worker_that_dies_mid_request_is_respawned_and_the_request_retried() {
    let mut worker = ManagedWorker::new("test_crash", "python", &crash_mock(), envs(1));
    worker
        .start()
        .await
        .expect("the mock worker did not start — is python on PATH?");

    let req = json!({"type": "ping"});

    // Request 1 is under the ceiling and answers normally.
    let responses = worker.request(&req).await.unwrap();
    assert!(!responses.is_empty(), "the first request must be answered");

    // Request 2 is over it: the worker exits without a `done` line. The pool respawns and
    // retries, and the caller gets an answer from a fresh process, on its request 1.
    let responses = worker.request(&req).await.unwrap();
    assert!(
        !responses.is_empty(),
        "a crash mid-request must be recovered, not surfaced to the caller"
    );

    worker.shutdown().await;
}

#[tokio::test]
async fn a_worker_shut_down_by_hand_starts_again() {
    // A ceiling nothing in this test reaches: what is under test is the explicit
    // stop/start cycle, not the crash path above.
    let mut worker = ManagedWorker::new("test_restart", "python", &crash_mock(), envs(1000));
    worker
        .start()
        .await
        .expect("the mock worker did not start — is python on PATH?");

    let req = json!({"type": "ping"});
    assert!(!worker.request(&req).await.unwrap().is_empty());

    worker.shutdown().await;
    worker.start().await.expect("a stopped worker must start again");

    assert!(
        !worker.request(&req).await.unwrap().is_empty(),
        "a restarted worker must serve requests"
    );

    worker.shutdown().await;
}

/// A worker that dies on every request dies on the retried one too, and that second
/// death is what the caller gets rather than an answer.
#[tokio::test]
async fn a_request_whose_retry_dies_too_returns_the_retrys_error() {
    let mut worker = ManagedWorker::new("test_retry", "python", &crash_mock(), envs(0));
    worker
        .start()
        .await
        .expect("the mock worker did not start — is python on PATH?");

    let err = worker.request(&json!({"type": "ping"})).await.unwrap_err();
    worker.shutdown().await;

    let text = err.to_string();
    assert!(
        matches!(err, WorkerError::Crashed(_)),
        "a retry that dies is a crash: {err:?}"
    );
    assert!(text.contains("exited before sending done"), "{text}");
}

/// An answer that is not JSON, such as a library printing on the protocol channel, is a
/// `Protocol` fault. The refusal quotes the start of the line, cut short, so the log says
/// whose output it was. `request` handles it as it handles a death: the worker is
/// replaced, the request retried, and the retry reads the same line.
#[tokio::test]
async fn an_answer_that_is_not_json_is_a_protocol_fault_quoting_the_line() {
    const CHARS: usize = 300;
    let mut worker = ManagedWorker::new("test_garbage", "python", &env_mock(), vec![]);
    worker
        .start()
        .await
        .expect("the mock worker did not start — is python on PATH?");

    let err = worker
        .request(&json!({"type": "garbage", "chars": CHARS}))
        .await
        .unwrap_err();
    worker.shutdown().await;

    let text = err.to_string();
    assert!(
        matches!(err, WorkerError::Protocol(_)),
        "a line that is not JSON is a protocol fault: {err:?}"
    );
    assert!(text.contains("invalid JSON from worker"), "{text}");
    let quoted = text
        .split_once(" — line: ")
        .map(|(_, line)| line)
        .unwrap_or_else(|| panic!("the refusal quotes no line: {text}"));
    assert!(quoted.starts_with("Loading ."), "the refusal must quote the line it read: {text}");
    assert!(
        quoted.len() < CHARS,
        "the quote is a preview, not the whole {CHARS}-character line: {} characters",
        quoted.len()
    );
}

/// A worker that dies before its `hello` on every start is started a fixed number of
/// times and then refused, and the refusal names that number. The number is counted off
/// the run, so a limit that lets one more start through fails here.
#[tokio::test]
async fn a_worker_that_never_starts_is_given_up_on_naming_the_limit() {
    let mut worker = ManagedWorker::new(
        "test_limit",
        "python",
        &env_mock(),
        vec![("MOCK_HELLO".into(), "exit".into())],
    );
    let req = json!({"type": "ping"});

    // The backoff doubles with every failed start, so a limit that never fires is
    // stopped here rather than slept out.
    const GIVE_UP: u32 = 6;
    let mut failed_starts = 0;
    let refusal = loop {
        let err = worker.request(&req).await.unwrap_err();
        let text = err.to_string();
        if text.contains("max restart attempts") {
            break err;
        }
        assert!(
            text.contains("exited before its hello line"),
            "every start before the limit fails at the handshake: {text}"
        );
        failed_starts += 1;
        assert!(
            failed_starts < GIVE_UP,
            "{failed_starts} starts failed and the pool is still starting the worker"
        );
    };

    let text = refusal.to_string();
    assert!(
        matches!(refusal, WorkerError::Crashed(_)),
        "giving up is a crash: {refusal:?}"
    );
    assert!(
        text.contains(&format!("max restart attempts ({failed_starts}) exceeded")),
        "the refusal must name the number of starts it allowed, {failed_starts}: {text}"
    );
    assert!(!worker.is_running(), "a worker given up on must not be left in the slot");
}
