//! A server started through `ensure_started` holds none of its caller's stdin, stdout or
//! stderr, so a caller reading the client's output reaches EOF when the client exits:
//! `server_core/README.md`, section "The two rules this crate exists to hold".
//!
//! A test binary of its own, holding one test, because the binary is all three processes.
//! Run by cargo, it starts itself as the caller with its three streams piped; the caller
//! starts itself as the server through `ensure_started`, which hands a child no arguments,
//! so the role travels in the environment. Nothing listens for the server, so the start
//! reports that it did not start while the server runs on, holding whatever it inherited.

use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use server_core::{Bootstrap, ServerId, ensure_started};

/// Which of the three processes this one is; unset under cargo.
const ROLE: &str = "SERVER_CORE_CALLER_STDIO_ROLE";
/// The directory holding the markers, the stop file and the server's state.
const SCRATCH: &str = "SERVER_CORE_CALLER_STDIO_SCRATCH";
/// The refused address the caller's start probes.
const ADDR: &str = "SERVER_CORE_CALLER_STDIO_ADDR";

const STARTED: &str = "started";
const EXITED: &str = "exited";
const STOP: &str = "stop";

/// The stand-in server. Only its label and log name are read: no address is derived from
/// it, the caller dialling the one it is handed.
const STAND_IN: ServerId = ServerId {
    module: "caller_stdio", name: "caller_stdio", label: "stand-in", marker: None, host: "127.0.0.1", port: 0,
};

/// How long the caller's start waits for a listener that never comes. The server writes
/// its start marker in milliseconds; the rest is a slow host's process start.
const START_TIMEOUT: Duration = Duration::from_secs(2);

/// The reported caller still had no EOF 15 s after the client exited.
const EOF_BOUND: Duration = Duration::from_secs(15);

/// Bounds the caller's run and the server's stop, so a test that goes wrong fails instead
/// of hanging the suite.
const BOUND: Duration = Duration::from_secs(60);

/// Outlasts every wait of the orchestrator, so an exit marker present before the stop file
/// says the server died early, and ends the server should the orchestrator die first.
const SERVER_LIFE: Duration = Duration::from_secs(120);

const POLL: Duration = Duration::from_millis(50);

#[tokio::test]
async fn a_started_server_holds_none_of_the_callers_stdio() {
    match std::env::var(ROLE).as_deref() {
        Ok("server") => serve(),
        Ok("caller") => call().await,
        _ => orchestrate(),
    }
}

fn scratch_from_env() -> PathBuf {
    PathBuf::from(std::env::var_os(SCRATCH).expect("the orchestrator names the scratch directory"))
}

/// Runs until the stop file appears, between its two markers.
fn serve() {
    let scratch = scratch_from_env();
    std::fs::write(scratch.join(STARTED), b"").expect("the start marker writes");
    let deadline = Instant::now() + SERVER_LIFE;
    while !scratch.join(STOP).exists() && Instant::now() < deadline {
        std::thread::sleep(POLL);
    }
    std::fs::write(scratch.join(EXITED), b"").expect("the exit marker writes");
}

/// Starts this binary as the server and exits 0 only where the start ran out of time,
/// which says the server was still running when the start gave up on it.
async fn call() {
    let scratch = scratch_from_env();
    let addr = std::env::var(ADDR).expect("the orchestrator names the address");
    let exe = std::env::current_exe().expect("this binary's path reads");
    // The server inherits the rest of this environment, the scratch directory with it.
    let envs = [(ROLE.to_string(), "server".to_string())];
    let state = scratch.join("state");
    let cfg = Bootstrap {
        addr: &addr,
        exe: Some(&exe),
        workdir: &scratch,
        envs: &envs,
        start_timeout: START_TIMEOUT,
        state_dir: &state,
    };
    let r = ensure_started(&STAND_IN, cfg).await;
    println!("ensure_started: {r:?}");
    let lived = r.is_err_and(|e| e.contains("did not start within"));
    std::process::exit(if lived { 0 } else { 1 });
}

/// The caller, and on drop the server it started: a failed assertion leaves no process
/// holding this test's streams.
struct Stopper {
    caller: Child,
    scratch: PathBuf,
}

impl Drop for Stopper {
    fn drop(&mut self) {
        let _ = self.caller.kill();
        let _ = self.caller.wait();
        let _ = std::fs::write(self.scratch.join(STOP), b"");
        if !self.scratch.join(STARTED).exists() {
            return;
        }
        let deadline = Instant::now() + BOUND;
        while !self.scratch.join(EXITED).exists() && Instant::now() < deadline {
            std::thread::sleep(POLL);
        }
    }
}

/// What `r` held, sent once it reached EOF.
fn read_to_eof(mut r: impl Read + Send + 'static) -> mpsc::Receiver<String> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = r.read_to_end(&mut buf);
        let _ = tx.send(String::from_utf8_lossy(&buf).into_owned());
    });
    rx
}

fn orchestrate() {
    let scratch = std::env::temp_dir().join(format!("server_core_caller_stdio_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&scratch);
    std::fs::create_dir_all(&scratch).expect("a scratch directory for this test");

    // Bound and not listening for the test's life: the caller's probe of it is refused.
    let held = tokio::net::TcpSocket::new_v4().expect("a socket");
    held.bind("127.0.0.1:0".parse().unwrap()).expect("a loopback port");
    let addr = held.local_addr().expect("the bound address").to_string();

    let mut cmd = Command::new(std::env::current_exe().expect("this binary's path reads"));
    server_core::hide_console_std(&mut cmd);
    cmd.arg("--nocapture")
        .env(ROLE, "caller")
        .env(SCRATCH, &scratch)
        .env(ADDR, &addr)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut guard = Stopper { caller: cmd.spawn().expect("this binary starts as the caller"), scratch: scratch.clone() };
    let mut stdin = guard.caller.stdin.take().expect("the caller's stdin is piped");
    let stdout = read_to_eof(guard.caller.stdout.take().expect("the caller's stdout is piped"));
    let stderr = read_to_eof(guard.caller.stderr.take().expect("the caller's stderr is piped"));

    let deadline = Instant::now() + BOUND;
    let status = loop {
        if let Some(s) = guard.caller.try_wait().expect("the caller's status reads") {
            break s;
        }
        assert!(Instant::now() < deadline, "the caller had not exited after {BOUND:?}");
        std::thread::sleep(POLL);
    };
    let eof_by = Instant::now() + EOF_BOUND;

    let out = stdout.recv_timeout(eof_by.saturating_duration_since(Instant::now()));
    let err = stderr.recv_timeout(eof_by.saturating_duration_since(Instant::now()));
    let wrote = stdin.write_all(b"x\n").and_then(|()| stdin.flush());
    // Checked after the three observations: a server that exits later made each of them
    // while it ran.
    let alive = scratch.join(STARTED).exists() && !scratch.join(EXITED).exists();
    let log = std::fs::read_to_string(scratch.join("state").join(STAND_IN.log_name())).unwrap_or_default();

    assert!(status.success(), "the caller's start did not leave a running server ({status}) — \
                               its stdout: {out:?}\nthe server's log:\n{log}");
    assert!(alive, "the server was not running when the caller's streams were checked, so \
                    the checks prove nothing — the server's log:\n{log}");
    assert!(out.is_ok(), "the caller's stdout was still open {EOF_BOUND:?} after it exited: \
                          the started server holds it");
    assert!(err.is_ok(), "the caller's stderr was still open {EOF_BOUND:?} after it exited: \
                          the started server holds it");
    assert!(wrote.is_err(), "a write to the caller's stdin went through after it exited: \
                             the started server holds its read end");

    drop(guard);
    assert!(scratch.join(EXITED).exists(), "the server did not stop within {BOUND:?} of the stop file");
    let _ = std::fs::remove_dir_all(&scratch);
}
