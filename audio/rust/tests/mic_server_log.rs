//! The built `mic_server`, its output sent to a file as a client's auto-start sends it.
//!
//! No test subscribes, so no device opens: each test reads the log, and one dials the port
//! the log names, which opens no device either.

#![cfg(feature = "server")]

use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

/// A `mic_server` with its own directory and log. Killed on `Drop`, so a failed assertion
/// does not leave a server behind.
struct Server {
    child: Child,
    log: PathBuf,
    dir: PathBuf,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Server {
    /// Starts one, or panics saying why. Every setting is made here, so nothing configured
    /// on the machine reaches the test. `extra` overrides a `MIC_SERVER__*` key.
    fn start(extra: &[(&str, &str)]) -> Self {
        // Named by pid and counter: this file's tests run in parallel.
        static NTH: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "onestt_mic_server_log_{}_{}",
            std::process::id(),
            NTH.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("a directory for this test");

        let log = dir.join("mic_server.log");
        let out = std::fs::File::create(&log).expect("a log file for the server");
        let err = out.try_clone().expect("the same file for both streams");

        let mut cmd = Command::new(env!("CARGO_BIN_EXE_mic_server"));
        // A test run from an IDE or a CI agent has no console, so on Windows a console
        // child would open a window of its own.
        server_core::hide_console_std(&mut cmd);
        cmd
            // No such file, so the checkout's `mic_server.toml` is not read.
            .env("MIC_SERVER_CONFIG", dir.join("no-such-config.toml"))
            .env("MIC_SERVER__HOST", "127.0.0.1")
            // Any free port, so none is shared with a running server: a test that dials
            // reads the port from the listening line.
            .env("MIC_SERVER__PORT", "0")
            .env("RUST_LOG", "info")
            // `tracing-subscriber` writes no colour under it, so the test would pass
            // whatever the server's own setup says.
            .env_remove("NO_COLOR")
            .stdin(Stdio::null())
            .stdout(Stdio::from(out))
            .stderr(Stdio::from(err));
        for (k, v) in extra {
            cmd.env(k, v);
        }
        let child = cmd.spawn().expect("mic_server is built by this crate and starts");

        Self { child, log, dir }
    }

    /// The server's log, for an assertion and a failure message.
    fn log_tail(&self) -> String {
        std::fs::read_to_string(&self.log)
            .unwrap_or_else(|e| format!("(the log at {} did not read: {e})", self.log.display()))
    }

    /// The `mic_server listening on` line once the server has written it, or a panic with
    /// the log if the server exits first or is not listening after 60s.
    fn listening_line(&mut self) -> String {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let log = self.log_tail();
            if let Some(line) = log.lines().find(|line| line.contains("mic_server listening on")) {
                return line.to_string();
            }
            if let Some(status) = self.child.try_wait().expect("the server's status reads") {
                panic!("the server exited {status} before it listened — the server's log:\n{log}");
            }
            assert!(
                Instant::now() < deadline,
                "the server was not listening after 60s — the server's log:\n{log}",
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

/// A client's auto-start sends both streams to a log file, which a person reads in an
/// editor: the server colours its log only on a terminal, so the file holds no ANSI escape.
#[test]
fn a_redirected_log_carries_no_colour_codes() {
    let mut server = Server::start(&[]);
    server.listening_line();
    let log = server.log_tail();
    assert!(
        !log.contains('\u{1b}'),
        "the server's log went to a file and still carries ANSI escapes:\n{log}",
    );

    // Removed only after a pass, once `Drop` stopped the server; a failure keeps the log.
    let dir = server.dir.clone();
    drop(server);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Under port 0 the listening line names the port the server bound, not the configured 0,
/// so a client can dial the address the log gives.
#[test]
fn the_listening_line_names_the_port_the_server_bound() {
    let mut server = Server::start(&[]);
    let line = server.listening_line();
    let addr: std::net::SocketAddr = line
        .split_whitespace()
        .find_map(|word| word.strip_prefix("ws://")?.strip_suffix("/ws"))
        .and_then(|addr| addr.parse().ok())
        .unwrap_or_else(|| panic!("the listening line names no ws://<address>/ws: {line}"));
    assert_ne!(addr.port(), 0, "the line names the configured port, not the bound one: {line}");
    if let Err(e) = std::net::TcpStream::connect(addr) {
        panic!("{addr}, read off the listening line, refused a connection: {e} — log:\n{}", server.log_tail());
    }

    let dir = server.dir.clone();
    drop(server);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A framing Silero does not run whole is refused before the bind: bound, the server would
/// declare it in `ready` and open the microphone on every subscribe under no VAD, or
/// under one reading part of each frame.
#[test]
fn a_framing_the_vad_cannot_run_is_refused_before_the_bind() {
    for (key, value, asked) in [
        ("MIC_SERVER__AUDIO__SAMPLE_RATE", "48000", "512 samples at 48000 Hz"),
        ("MIC_SERVER__AUDIO__MIC_CHUNK_SAMPLES", "1024", "1024 samples at 16000 Hz"),
    ] {
        let mut server = Server::start(&[(key, value)]);
        let deadline = Instant::now() + Duration::from_secs(60);
        let status = loop {
            if let Some(status) = server.child.try_wait().expect("the server's status reads") {
                break status;
            }
            let log = server.log_tail();
            assert!(!log.contains("listening on"), "{key}={value}: the server bound — log:\n{log}");
            assert!(
                Instant::now() < deadline,
                "{key}={value}: the server was still running after 60s — log:\n{log}",
            );
            std::thread::sleep(Duration::from_millis(50));
        };
        let log = server.log_tail();
        assert!(!status.success(), "{key}={value}: the server exited {status} — log:\n{log}");
        assert!(!log.contains("listening on"), "{key}={value}: the server bound — log:\n{log}");
        for named in [asked, "512 samples at 16000 Hz", "256 samples at 8000 Hz"] {
            assert!(log.contains(named), "{key}={value}: the log does not name {named:?}:\n{log}");
        }

        let dir = server.dir.clone();
        drop(server);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
