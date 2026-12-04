//! What `PythonWorker::spawn` puts in the worker's environment, and what it does not.
//!
//! The caller states the worker's `PYTHONPATH`, and these tests hold this crate to adding
//! none of its own.

use serde_json::json;
use worker_core::PythonWorker;

mod common;
use common::env_mock;

/// Start the mock with `envs` and read back the environment it sees.
async fn env_of(envs: &[(&str, &str)]) -> serde_json::Value {
    let mut w = PythonWorker::spawn("python", &env_mock(), envs)
        .expect("the mock worker did not start — is python on PATH?");
    // Below `ManagedWorker`, so the test reads the `hello` that `start` would.
    w.hello().await.expect("the mock announces itself");
    w.send(&json!({"type": "env"})).await.unwrap();
    let responses = w.read_until_done().await.unwrap();
    w.kill().await;
    responses.into_iter().next().unwrap()
}

#[tokio::test]
async fn spawn_invents_no_pythonpath() {
    let seen = env_of(&[]).await;
    let expected = std::env::var("PYTHONPATH").unwrap_or_else(|_| "<unset>".into());
    assert_eq!(
        seen["pythonpath"].as_str().unwrap(),
        expected,
        "spawn must pass this process's PYTHONPATH through untouched, not derive one"
    );
}

#[tokio::test]
async fn spawn_passes_the_callers_pythonpath_through() {
    let stated = "/nowhere/one";
    let seen = env_of(&[("PYTHONPATH", stated)]).await;
    assert_eq!(seen["pythonpath"].as_str().unwrap(), stated);
}

#[tokio::test]
async fn spawn_passes_arbitrary_caller_env() {
    let seen = env_of(&[("WORKER_CORE_TEST", "value")]).await;
    assert_eq!(seen["custom"].as_str().unwrap(), "value");
}

/// `PYTHONIOENCODING`, the one key this crate sets; the reason is beside it in
/// `PythonWorker::spawn_with_timeout`.
#[tokio::test]
async fn spawn_forces_utf8_io() {
    let seen = env_of(&[]).await;
    assert_eq!(seen["ioencoding"].as_str().unwrap(), "utf-8");
}
