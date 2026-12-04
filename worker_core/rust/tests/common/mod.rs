//! The mock workers every integration test here starts. Not a target of its own: cargo
//! builds only the files directly under `tests/`.

use std::path::PathBuf;
use std::time::Duration;

use worker_core::PythonWorker;

/// The path of the mock `name` beside these tests.
pub fn mock_script(name: &str) -> String {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join(name)
        .to_string_lossy()
        .into_owned()
}

/// The mock whose answers each request type chooses, and whose `hello` `MOCK_HELLO` sets.
pub fn env_mock() -> String {
    mock_script("mock_worker_env.py")
}

/// An [`env_mock`] worker whose own line bound is `read_timeout`, past its handshake. The
/// `hello` is read under a bound of its own, so a slow interpreter start cannot fail a test.
// Each test target compiles this module whole, and only `cancel.rs` and `read_bounds.rs`
// call this.
#[allow(dead_code)]
pub async fn env_worker(read_timeout: Duration) -> PythonWorker {
    let mut w = PythonWorker::spawn_with_timeout("python", &env_mock(), &[], read_timeout)
        .expect("the mock worker did not start — is python on PATH?");
    w.hello_within(Duration::from_secs(30)).await.expect("the mock announces itself");
    w
}
