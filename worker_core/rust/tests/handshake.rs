//! The `hello` line: what a managed worker has to say before it is used. Each refusal is
//! checked for its text as well as its kind, because the text tells an operator, the person
//! who runs the servers on a machine, what the worker sent.
//!
//! The mock imports only the standard library, so these need no `PYTHONPATH`.

use worker_core::{ManagedWorker, PROTOCOL, WorkerError};

mod common;
use common::env_mock;

/// A managed worker on the mock, with `MOCK_HELLO` deciding what it announces.
fn worker(hello: &str) -> ManagedWorker {
    ManagedWorker::new(
        "handshake",
        "python",
        &env_mock(),
        vec![("MOCK_HELLO".into(), hello.into())],
    )
}

#[tokio::test]
async fn a_worker_that_announces_itself_starts() {
    let mut w = worker("1");
    w.start()
        .await
        .expect("a hello on this protocol is what a worker is supposed to write");
    assert!(w.is_running(), "the handshake must leave the worker in the slot");
    w.shutdown().await;
}

/// A worker that does not announce itself, or a library that printed to stdout: the
/// first line on the protocol channel is not a hello. The message quotes the line, to
/// say whose it was.
#[tokio::test]
async fn a_worker_that_writes_something_else_first_is_refused_naming_the_line() {
    let mut w = worker("off");
    let err = w.start().await.unwrap_err();
    let text = err.to_string();
    assert!(
        matches!(err, WorkerError::Protocol(_)),
        "a first line that is not a hello is a protocol fault: {err:?}"
    );
    assert!(text.contains("not a hello"), "{text}");
    assert!(
        text.contains(r#"{"type":"ready"}"#),
        "the refusal must quote the line it read: {text}"
    );
    assert!(!w.is_running(), "a refused worker must not be kept");
}

/// A version this host, the Rust side of the pipe, does not read. Both numbers, because
/// either one alone leaves the reader asking which side is behind.
#[tokio::test]
async fn a_worker_of_another_protocol_is_refused_naming_both_numbers() {
    let ahead = PROTOCOL + 1;
    let mut w = worker(&ahead.to_string());
    let err = w.start().await.unwrap_err();
    let text = err.to_string();
    assert!(
        matches!(err, WorkerError::Protocol(_)),
        "a version mismatch is a protocol fault: {err:?}"
    );
    assert!(
        text.contains(&format!("protocol {ahead}")) && text.contains(&format!("speaks {PROTOCOL}")),
        "the refusal must name what the worker speaks and what this host speaks: {text}"
    );
    assert!(!w.is_running(), "a refused worker must not be kept");
}

/// The process died on the way up: a bad interpreter, a missing import, a machine the
/// worker refuses to run on. There is no line to quote, so the message names the script.
#[tokio::test]
async fn a_worker_that_dies_before_its_hello_is_refused_as_a_crash() {
    let mut w = worker("exit");
    let err = w.start().await.unwrap_err();
    let text = err.to_string();
    assert!(
        matches!(err, WorkerError::Crashed(_)),
        "a process that is already gone is a crash, not a protocol fault: {err:?}"
    );
    assert!(text.contains("exited before its hello line"), "{text}");
    assert!(text.contains("mock_worker_env.py"), "the refusal must name the script: {text}");
    assert!(!w.is_running(), "a refused worker must not be kept");
}
