//! The OS stop signal, a server's open sessions, and how long a server waits for what it
//! owns when told to stop.

use std::time::Duration;

use tokio::sync::{oneshot, watch};
use tokio::task::JoinHandle;
use tracing::{error, info, warn};

/// Seconds a shutdown waits for what it owns to come free: a worker slot, a session, a
/// device. Bounded so a running transcription or a subscriber that stopped reading cannot
/// hold the process open; without any wait the process exit still ends the worker and
/// closes the sockets, cutting what they were doing. docs/history.md, section "Two singletons, and why the servers
/// are the shape they are".
pub const SHUTDOWN_GRACE_S: u64 = 10;

/// Resolves when the OS asks this process to stop: Ctrl-C everywhere, plus SIGTERM on
/// Unix and Ctrl-Break on Windows, the one stop signal a script can send another console
/// process (`GenerateConsoleCtrlEvent`). A server killed without its shutdown step leaves
/// its worker holding the model until it notices the closed pipe: an idle one at stdin
/// EOF, one in a transcription when it writes the answer.
pub async fn shutdown_signal() {
    let ctrl_c = async {
        if let Err(e) = tokio::signal::ctrl_c().await {
            error!("ctrl-c handler failed: {}", e);
            std::future::pending::<()>().await;
        }
    };

    #[cfg(windows)]
    let secondary = async {
        match tokio::signal::windows::ctrl_break() {
            Ok(mut s) => { s.recv().await; }
            Err(e) => {
                warn!("no ctrl-break handler: {}", e);
                std::future::pending::<()>().await;
            }
        }
    };

    #[cfg(unix)]
    let secondary = async {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut s) => { s.recv().await; }
            Err(e) => {
                warn!("no SIGTERM handler: {}", e);
                std::future::pending::<()>().await;
            }
        }
    };

    tokio::select! {
        _ = ctrl_c => {}
        _ = secondary => {}
    }
}

/// A server's open sessions, owned by its serve task. A WebSocket session runs in a task
/// axum spawns for the upgrade, and axum's graceful shutdown waits for its connection tasks
/// alone, which end at the upgrade: the serve task waits for the sessions through this.
pub struct Sessions {
    stop: watch::Sender<bool>,
}

impl Sessions {
    pub fn new() -> Self {
        // No receiver is kept here, so `closed` counts the sessions' handles alone.
        let (stop, _) = watch::channel(false);
        Self { stop }
    }

    /// The handle one session holds for as long as it is open; dropping it is the
    /// session's end.
    pub fn session(&self) -> SessionStop {
        SessionStop { stop: self.stop.subscribe() }
    }

    /// Tells every session to stop and resolves once each has dropped its handle, at once
    /// when none is open.
    pub async fn close(self) {
        self.stop.send_replace(true);
        self.stop.closed().await;
    }
}

/// One session's view of [`Sessions`].
#[derive(Clone)]
pub struct SessionStop {
    stop: watch::Receiver<bool>,
}

impl SessionStop {
    /// Resolves once [`Sessions::close`] was called or the [`Sessions`] dropped. Cancel-safe,
    /// so it can be a `select!` arm polled again for every frame.
    pub async fn stopping(&mut self) {
        // An error is the `Sessions` dropped, which stops a session as `close` does.
        let _ = self.stop.wait_for(|stopped| *stopped).await;
    }
}

/// Closes a server's sessions once [`shutdown_signal`] has resolved: `stop` ends the serve
/// task's graceful shutdown, and `server`, that task, gets [`SHUTDOWN_GRACE_S`] to finish.
/// The serve task returns after [`Sessions::close`], so it ends with the last session, and
/// a session still open after the grace is left to the process exit.
pub async fn close_sessions(stop: oneshot::Sender<()>, server: JoinHandle<std::io::Result<()>>) {
    info!("[Shutdown] stop signal — closing sessions");
    let _ = stop.send(());
    match tokio::time::timeout(Duration::from_secs(SHUTDOWN_GRACE_S), server).await {
        Ok(Ok(Err(e))) => warn!("[Shutdown] server ended with an error: {}", e),
        Ok(_) => info!("[Shutdown] sessions closed"),
        Err(_) => warn!("[Shutdown] sessions still open after {}s — continuing", SHUTDOWN_GRACE_S),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::Future;
    use std::pin::{Pin, pin};
    use std::task::Poll;
    use std::time::Instant;

    /// One poll, so a test tells "not yet" from "never" without a timer.
    async fn poll_once<F: Future>(mut future: Pin<&mut F>) -> Poll<F::Output> {
        std::future::poll_fn(|cx| Poll::Ready(future.as_mut().poll(cx))).await
    }

    /// The bound a shutdown gives a wait, so a wait that never ends fails the test.
    const GRACE: Duration = Duration::from_secs(SHUTDOWN_GRACE_S);

    #[tokio::test]
    async fn close_resolves_only_once_every_session_has_dropped_its_handle() {
        let sessions = Sessions::new();
        let first = sessions.session();
        let second = first.clone();
        let mut closing = pin!(sessions.close());
        assert!(poll_once(closing.as_mut()).await.is_pending(), "two sessions are open");
        drop(first);
        assert!(poll_once(closing.as_mut()).await.is_pending(), "one session is still open");
        drop(second);
        tokio::time::timeout(GRACE, closing).await.expect("the last session ended");
    }

    #[tokio::test]
    async fn a_session_sees_the_stop_on_close_and_when_the_sessions_are_dropped() {
        let sessions = Sessions::new();
        let mut stop = sessions.session();
        assert!(poll_once(pin!(stop.stopping())).await.is_pending(), "nothing has stopped yet");
        let closing = tokio::spawn(sessions.close());
        tokio::time::timeout(GRACE, stop.stopping()).await.expect("close reached the session");
        drop(stop);
        tokio::time::timeout(GRACE, closing)
            .await
            .expect("close returned once the session ended")
            .expect("the close task ran");

        let sessions = Sessions::new();
        let mut stop = sessions.session();
        drop(sessions);
        tokio::time::timeout(GRACE, stop.stopping()).await.expect("a dropped Sessions stops its sessions");
    }

    #[tokio::test]
    async fn close_with_no_session_open_returns_at_once() {
        let sessions = Sessions::new();
        drop(sessions.session());
        assert!(poll_once(pin!(sessions.close())).await.is_ready(), "no session is open");
    }

    /// The stop reaches the serve task, so the wait ends with the task and not with the
    /// grace period.
    #[tokio::test]
    async fn close_sessions_returns_once_the_server_stops() {
        let (stop, stopped) = oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            let _ = stopped.await;
            Ok(())
        });
        let t0 = Instant::now();
        close_sessions(stop, server).await;
        assert!(t0.elapsed() < Duration::from_secs(SHUTDOWN_GRACE_S),
                "it waited out the grace: {:?}", t0.elapsed());
    }
}
