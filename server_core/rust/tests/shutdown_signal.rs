//! `shutdown_signal` resolved by the OS: the future is polled once, which installs its
//! handlers, then this process signals itself.
//!
//! A test binary of its own, holding one test, because a signal reaches the whole process
//! and would resolve any other test's future.
//!
//! Unix only: `GenerateConsoleCtrlEvent` sends Ctrl-Break to a console process group, so
//! raised from inside a test it would reach cargo as well.
#![cfg(unix)]

use std::future::Future;
use std::pin::pin;
use std::task::Poll;
use std::time::Duration;

/// Delivery takes microseconds. The bound is there so a handler that never fires fails
/// the test instead of hanging the suite.
const BOUND: Duration = Duration::from_secs(5);

fn send(signal: &str) {
    let mut cmd = std::process::Command::new("sh");
    cmd.args(["-c", &format!("kill -{signal} {}", std::process::id())]);
    server_core::hide_console_std(&mut cmd);
    let status = cmd.status().expect("sh runs");
    assert!(status.success(), "kill -{signal} failed: {status}");
}

async fn resolves_on(signal: &str) {
    let mut stop = pin!(server_core::shutdown_signal());
    // A signal sent before this poll would meet no handler and take its default action,
    // which ends the test process instead of resolving anything.
    let first = std::future::poll_fn(|cx| Poll::Ready(stop.as_mut().poll(cx))).await;
    assert!(first.is_pending(), "shutdown_signal resolved before any signal was sent");

    send(signal);
    tokio::time::timeout(BOUND, stop)
        .await
        .unwrap_or_else(|_| panic!("SIG{signal} did not resolve shutdown_signal within {BOUND:?}"));
}

#[tokio::test]
async fn ctrl_c_and_a_supervisors_sigterm_each_resolve_it() {
    resolves_on("INT").await;
    resolves_on("TERM").await;
}
