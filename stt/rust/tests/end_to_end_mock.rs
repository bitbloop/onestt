//! The whole chain with no model: client, `stt_server`, worker, text.
//!
//! The tests that start the built server binary, let it spawn a worker over a real pipe
//! and read text back off a real WebSocket; the crate's other tests cover one link each.
//! `tests/mock_worker_stt.py` needs no faster-whisper and reports the sample count and
//! rate it received, so a host (the Rust side of the worker pipe) that decoded the binary
//! frame wrongly, spawned the worker in the wrong directory or misread `ready` fails here.

#![cfg(all(feature = "server", feature = "client"))]

use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use stt_core::client::{SttClient, SttClientConfig};

/// What the mock answers for one second of 16 kHz audio, written as a literal: a string
/// built from the numbers the test sends would match whatever crossed the wire.
const HEARD_ONE_SECOND: &str = "heard 16000 samples at 16000Hz";

/// The mock worker this crate's in-process tests also spawn.
fn mock_worker() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests").join("mock_worker_stt.py")
}

/// An `stt_server` on a port of its own choosing, with its own module directory and log,
/// and the mock worker where the server looks for the real one. Killed on `Drop`, so a failed assertion does not
/// leave a port and a Python child behind.
struct Server {
    child: Child,
    log: PathBuf,
    module_dir: PathBuf,
    url: String,
    addr: String,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Server {
    /// Starts one and waits for its listening line, or panics saying why. Every setting is
    /// made here, so nothing configured on the machine reaches the test. `extra` reaches the
    /// worker, for `MOCK_STT_*`.
    fn start(extra: &[(&str, &str)]) -> Self {
        let mut server = Self::spawn(extra);
        server.wait_listening();
        server
    }

    /// Starts one without waiting for it to bind, for a test that expects it not to. It
    /// binds port 0 and its listening line names the port it got: a port picked here and
    /// released before the server binds it could be taken by a sibling test's server.
    fn spawn(extra: &[(&str, &str)]) -> Self {
        // The mock goes where `Paths::resolve` looks for the worker, so the server runs as
        // it ships. Named by pid and counter: this file's tests run in parallel.
        static NTH: AtomicUsize = AtomicUsize::new(0);
        let module_dir = std::env::temp_dir().join(format!(
            "onestt_e2e_mock_{}_{}",
            std::process::id(),
            NTH.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&module_dir);
        let python_dir = module_dir.join("python");
        std::fs::create_dir_all(&python_dir).expect("a module directory for this test");
        std::fs::copy(mock_worker(), python_dir.join("worker_stt.py"))
            .expect("the mock worker copies into the temp module");
        // No `worker_core/python` under the temp root, which the mock does not need.

        let log = module_dir.join("stt_server.log");
        let out = std::fs::File::create(&log).expect("a log file for the server");
        let err = out.try_clone().expect("the same file for both streams");

        let mut cmd = Command::new(env!("CARGO_BIN_EXE_stt_server"));
        // A test run from an IDE or a CI agent has no console, so on Windows a console
        // child would open a window of its own.
        server_core::hide_console_std(&mut cmd);
        cmd
            // No such file, so the checkout's `stt_server.toml` is not read.
            .env("STT_SERVER_CONFIG", module_dir.join("no-such-config.toml"))
            .env("STT_SERVER__HOST", "127.0.0.1")
            .env("STT_SERVER__PORT", "0")
            .env("STT_SERVER__MODULE_DIR", &module_dir)
            // Any `python` on PATH runs the mock.
            .env("STT_SERVER__PYTHON_EXE", "python")
            // The client side reads it for `start.lock`; this keeps the run out of the
            // machine's state directory.
            .env("STT_STATE_DIR", &module_dir)
            .env("RUST_LOG", "info")
            .stdin(Stdio::null())
            .stdout(Stdio::from(out))
            .stderr(Stdio::from(err));
        for (k, v) in extra {
            cmd.env(k, v);
        }
        let child = cmd.spawn().expect("stt_server is built by this crate and starts");

        Self {
            child,
            log,
            module_dir: module_dir.clone(),
            url: String::new(),
            addr: String::new(),
        }
    }

    /// Reads the url and address off the listening line, or panics with the log if the
    /// server exits first or is not listening after 60s.
    fn wait_listening(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(60);
        let line = loop {
            let log = self.log_tail();
            if let Some(line) = log.lines().find(|line| line.contains("stt_server listening on")) {
                break line.to_string();
            }
            if let Some(status) = self.child.try_wait().expect("the server's status reads") {
                panic!("the server exited {status} before it listened — the server's log:\n{log}");
            }
            assert!(Instant::now() < deadline, "the server was not listening after 60s — the server's log:\n{log}");
            std::thread::sleep(Duration::from_millis(50));
        };
        let url = line
            .split_whitespace()
            .find(|word| word.starts_with("ws://"))
            .unwrap_or_else(|| panic!("the listening line names no ws:// url: {line}"));
        let addr = url
            .strip_prefix("ws://")
            .and_then(|rest| rest.strip_suffix("/ws"))
            .unwrap_or_else(|| panic!("the listening line's url is not ws://<address>/ws: {line}"));
        self.url = url.to_string();
        self.addr = addr.to_string();
    }

    /// How to reach it, with auto-start off so the client cannot start a second server.
    /// Not named `client_config`, which it does not exercise.
    fn dialled_at(&self) -> SttClientConfig {
        SttClientConfig {
            url: self.url.clone(),
            addr: self.addr.clone(),
            exe: None,
            state_dir: self.module_dir.clone(),
            ..Default::default()
        }
    }

    /// The server's log, for a failure message.
    fn log_tail(&self) -> String {
        std::fs::read_to_string(&self.log)
            .unwrap_or_else(|e| format!("(the log at {} did not read: {e})", self.log.display()))
    }
}

/// Connects once the server has bound. The server binds before its worker exists, so the
/// first `transcribe` waits out the bring-up (start the worker, read its `hello`, warm the
/// model), and that wait is part of the test.
async fn connected(server: &Server) -> SttClient {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let last = match SttClient::connect(&server.dialled_at()).await {
            Ok(c) => return c,
            Err(e) => e,
        };
        assert!(
            Instant::now() < deadline,
            "the server never accepted a connection (last error: {last}) — the server's log:\n{}",
            server.log_tail(),
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// One second of silence at the given rate; the mock counts samples and reads none.
fn one_second(rate: u32) -> Vec<i16> {
    vec![0; rate as usize]
}

/// Client → server → worker → text, across two process boundaries and a socket.
#[tokio::test]
async fn a_second_of_audio_crosses_the_whole_chain_and_the_worker_reports_what_it_heard() {
    let server = Server::start(&[]);
    let mut stt = connected(&server).await;

    assert_eq!(stt.sample_rate, 16000, "the server declared the module's own rate");
    assert_eq!(stt.language, "en", "and the module's own language");
    assert_eq!(stt.protocol, stt_core::protocol::PROTOCOL, "and the version this client speaks");

    let text = stt
        .transcribe(&one_second(stt.sample_rate), stt.sample_rate)
        .await
        .unwrap_or_else(|e| panic!("the transcription failed: {e} — the server's log:\n{}", server.log_tail()));
    assert_eq!(text, HEARD_ONE_SECOND, "the server's log:\n{}", server.log_tail());

    let hop = stt.last_hop.expect("the shipped server stamps every reply");
    assert!(hop.round_trip_ms >= hop.server_ms.saturating_sub(1), "{hop:?}");

    // A second utterance reuses the parked worker: `bring_up` logs `ready in` once.
    let again = stt
        .transcribe(&one_second(stt.sample_rate), stt.sample_rate)
        .await
        .unwrap_or_else(|e| panic!("the second transcription failed: {e} — log:\n{}", server.log_tail()));
    assert_eq!(again, HEARD_ONE_SECOND);
    assert_eq!(
        server.log_tail().matches("ready in").count(),
        1,
        "one bring-up for two utterances — the server's log:\n{}",
        server.log_tail()
    );
    assert!(stt.stop().await.is_ok());

    // A redirected log carries no colour codes.
    assert!(
        !server.log_tail().contains('\u{1b}'),
        "the server's log went to a file and still carries ANSI escapes:\n{}",
        server.log_tail()
    );

    // Removed only after a pass, once `Drop` stopped the server; a failure keeps the log.
    let module_dir = server.module_dir.clone();
    drop(server);
    let _ = std::fs::remove_dir_all(&module_dir);
}

/// A browser sends `Origin` on every WebSocket handshake, so the shipped server refuses a
/// handshake carrying one with 403 and keeps serving clients that send none.
#[tokio::test]
async fn a_handshake_carrying_an_origin_is_refused() {
    use tokio_tungstenite::tungstenite::Error;
    use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
    use tokio_tungstenite::tungstenite::http::{HeaderValue, header::ORIGIN};

    let server = Server::start(&[]);
    // Retried on an I/O error, as `connected` retries.
    let deadline = Instant::now() + Duration::from_secs(60);
    let refused = loop {
        let mut request = server.url.as_str().into_client_request().expect("the server's url is a request");
        request.headers_mut().insert(ORIGIN, HeaderValue::from_static("http://evil.example"));
        match tokio_tungstenite::connect_async(request).await {
            Err(Error::Io(_)) if Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            other => break other,
        }
    };
    match refused {
        Err(Error::Http(response)) => assert_eq!(
            response.status(), 403, "the server's log:\n{}", server.log_tail()
        ),
        Err(e) => panic!("the handshake failed but was not refused: {e} — log:\n{}", server.log_tail()),
        Ok(_) => panic!("a handshake carrying Origin was upgraded — log:\n{}", server.log_tail()),
    }
    // Quoted: the origin is logged in its escaped form, not as the bytes a page sent.
    assert!(server.log_tail().contains("\"http://evil.example\""), "{}", server.log_tail());

    let mut stt = connected(&server).await;
    assert_eq!(stt.protocol, stt_core::protocol::PROTOCOL, "the same server serves a client with no Origin");
    assert!(stt.stop().await.is_ok());

    let module_dir = server.module_dir.clone();
    drop(server);
    let _ = std::fs::remove_dir_all(&module_dir);
}

/// A configured rate outside the range is refused before the bind: bound, the server would
/// declare it in `ready` and refuse it on every request that takes it. The worker and the
/// interpreter pass their checks here, so the rate is the refusal that fires. The bind is
/// read from the server's log: under port 0 there is no port to dial.
#[test]
fn a_configured_rate_outside_the_range_is_refused_before_the_bind() {
    let mut server = Server::spawn(&[("STT_SERVER__STT__SAMPLE_RATE", "4000")]);
    let deadline = Instant::now() + Duration::from_secs(60);
    let status = loop {
        if let Some(status) = server.child.try_wait().expect("the server's status reads") {
            break status;
        }
        let log = server.log_tail();
        assert!(!log.contains("listening on"), "the server bound — the server's log:\n{log}");
        assert!(Instant::now() < deadline, "the server was still running after 60s — the server's log:\n{log}");
        std::thread::sleep(Duration::from_millis(50));
    };
    let log = server.log_tail();
    assert!(!status.success(), "the server exited {status} — the server's log:\n{log}");
    assert!(!log.contains("listening on"), "the server bound — the server's log:\n{log}");
    let refusals: Vec<&str> = log
        .lines()
        .filter(|line| line.contains("stt.sample_rate 4000 Hz is outside the 8000-192000 Hz"))
        .collect();
    assert_eq!(refusals.len(), 1, "one line names the key, the value and the range — log:\n{log}");

    let module_dir = server.module_dir.clone();
    drop(server);
    let _ = std::fs::remove_dir_all(&module_dir);
}

/// Under port 0 the listening line names the port the server bound, not the configured 0,
/// so a client can dial the address the log gives. It is also the line this file's
/// refusal test asserts absent, which would pass on any renamed line but for this test.
#[tokio::test]
async fn the_listening_line_names_the_port_the_server_bound() {
    let mut server = Server::spawn(&[]);
    let deadline = Instant::now() + Duration::from_secs(60);
    let line = loop {
        let log = server.log_tail();
        if let Some(line) = log.lines().find(|line| line.contains("stt_server listening on")) {
            break line.to_string();
        }
        if let Some(status) = server.child.try_wait().expect("the server's status reads") {
            panic!("the server exited {status} before it listened — the server's log:\n{log}");
        }
        assert!(Instant::now() < deadline, "the server was not listening after 60s — the server's log:\n{log}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    let url = line
        .split_whitespace()
        .find(|word| word.starts_with("ws://"))
        .unwrap_or_else(|| panic!("the listening line names no ws:// url: {line}"));
    let addr: std::net::SocketAddr = url
        .strip_prefix("ws://")
        .and_then(|rest| rest.strip_suffix("/ws"))
        .and_then(|addr| addr.parse().ok())
        .unwrap_or_else(|| panic!("the listening line's url is not ws://<address>/ws: {line}"));
    assert_ne!(addr.port(), 0, "the line names the configured port, not the bound one: {line}");

    // Dialled as the line reads, with auto-start off so the client cannot start a server.
    let dialled = SttClientConfig {
        url: url.to_string(),
        addr: addr.to_string(),
        exe: None,
        state_dir: server.module_dir.clone(),
        ..Default::default()
    };
    let mut stt = SttClient::connect(&dialled)
        .await
        .unwrap_or_else(|e| panic!("{url}, read off the listening line, did not connect: {e} — log:\n{}", server.log_tail()));
    assert_eq!(stt.protocol, stt_core::protocol::PROTOCOL, "the server there declared this client's protocol");
    assert!(stt.stop().await.is_ok());

    let module_dir = server.module_dir.clone();
    drop(server);
    let _ = std::fs::remove_dir_all(&module_dir);
}

/// What the worker is told to run, through the config chain `stt_server` loads: `auto` and
/// its two bounds by default, and a model named in `STT_SERVER__STT__MODEL` as named.
#[tokio::test]
async fn the_worker_is_told_auto_by_default_and_a_named_model_as_named() {
    for (extra, told) in [
        (&[][..], "mock worker: STT_MODEL=auto STT_LONGEST_REQUEST_S=524.288 STT_ANSWER_WITHIN_S=120"),
        (&[("STT_SERVER__STT__MODEL", "small.en")][..], "mock worker: STT_MODEL=small.en "),
    ] {
        let server = Server::start(extra);
        let mut stt = connected(&server).await;
        // Answered, so the worker has started and written its line.
        stt.transcribe(&one_second(stt.sample_rate), stt.sample_rate)
            .await
            .unwrap_or_else(|e| panic!("the transcription failed: {e} — log:\n{}", server.log_tail()));
        assert!(stt.stop().await.is_ok());
        assert!(server.log_tail().contains(told), "{extra:?}: the server's log:\n{}", server.log_tail());

        let module_dir = server.module_dir.clone();
        drop(server);
        let _ = std::fs::remove_dir_all(&module_dir);
    }
}

/// Across the real socket and pipe, a worker that hears nothing gives the client
/// `Ok("")`, not an error.
#[tokio::test]
async fn an_empty_transcript_is_ok_across_a_real_socket() {
    let server = Server::start(&[("MOCK_STT_EMPTY", "1")]);
    let mut stt = connected(&server).await;

    let text = stt
        .transcribe(&one_second(stt.sample_rate), stt.sample_rate)
        .await
        .unwrap_or_else(|e| panic!("silence came back as an error: {e} — the server's log:\n{}", server.log_tail()));
    assert_eq!(text, "", "the mock under MOCK_STT_EMPTY answers nothing — log:\n{}", server.log_tail());
    assert!(stt.stop().await.is_ok());

    let module_dir = server.module_dir.clone();
    drop(server);
    let _ = std::fs::remove_dir_all(&module_dir);
}

/// A stop with one session mid-request and one idle: the request in flight is answered,
/// each session then gets a close frame, and the log says the sessions closed only once
/// they had. Unix only, as `server_core`'s signal test is: the stop is a signal to the
/// server's process.
#[cfg(unix)]
#[tokio::test]
async fn a_stop_answers_the_request_in_flight_then_closes_every_session() {
    use futures_util::{SinkExt as _, StreamExt as _};
    use tokio_tungstenite::tungstenite::{Error, Message};
    use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

    type Session = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

    /// The next message on a session. Bounded, so a session the stop does not reach fails
    /// the test instead of hanging it.
    async fn next_on(ws: &mut Session, who: &str, server: &Server) -> Message {
        match tokio::time::timeout(Duration::from_secs(60), ws.next()).await {
            Ok(Some(Ok(msg))) => msg,
            other => panic!("the {who} session read {other:?} — log:\n{}", server.log_tail()),
        }
    }

    // Long enough that a signal sent once the log shows the request lands while the worker
    // holds it, and inside `SHUTDOWN_GRACE_S`, so the answer is not cut.
    const HOLD_S: &str = "2";
    let mut server = Server::start(&[("MOCK_STT_HOLD_S", HOLD_S)]);
    let deadline = Instant::now() + Duration::from_secs(60);

    // Two sessions, each greeted. Retried on an I/O error, as `connected` retries.
    let mut sessions = Vec::new();
    for _ in 0..2 {
        let mut ws = loop {
            match tokio_tungstenite::connect_async(server.url.as_str()).await {
                Ok((ws, _)) => break ws,
                Err(Error::Io(_)) if Instant::now() < deadline => {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
                Err(e) => panic!("the server never upgraded a connection: {e} — log:\n{}", server.log_tail()),
            }
        };
        match ws.next().await {
            Some(Ok(Message::Text(ready))) if ready.contains("\"ready\"") => {}
            other => panic!("a session was not greeted with ready: {other:?} — log:\n{}", server.log_tail()),
        }
        sessions.push(ws);
    }
    let (mut busy, mut idle) = (sessions.remove(0), sessions.remove(0));

    busy.send(Message::Text(r#"{"type":"transcribe"}"#.into())).await.expect("the header is sent");
    let pcm = stt_core::pipeline::encode_i16_le(&one_second(16000));
    busy.send(Message::Binary(pcm.into())).await.expect("the audio is sent");
    loop {
        if server.log_tail().contains("[transcribe] recv") {
            break;
        }
        assert!(Instant::now() < deadline, "the request never arrived — log:\n{}", server.log_tail());
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let mut kill = Command::new("sh");
    kill.args(["-c", &format!("kill -TERM {}", server.child.id())]);
    server_core::hide_console_std(&mut kill);
    assert!(kill.status().expect("sh runs").success(), "kill -TERM failed");

    let answer = next_on(&mut busy, "busy", &server).await;
    let Message::Text(answer) = answer else { panic!("the busy session read {answer:?} before its answer") };
    let answer: serde_json::Value = serde_json::from_str(&answer).expect("the answer is JSON");
    assert_eq!(answer["text"], HEARD_ONE_SECOND, "the request in flight is answered: {answer}");
    for (ws, who) in [(&mut busy, "busy"), (&mut idle, "idle")] {
        match next_on(ws, who, &server).await {
            Message::Close(Some(frame)) => assert_eq!(u16::from(frame.code), 1001, "{who}: {frame:?}"),
            other => panic!("the {who} session read {other:?} where a close frame was due"),
        }
    }

    let status = loop {
        if let Some(status) = server.child.try_wait().expect("the server's status reads") {
            break status;
        }
        assert!(Instant::now() < deadline, "the server was still running after 60s — log:\n{}", server.log_tail());
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    let log = server.log_tail();
    assert!(status.success(), "the server exited {status} — log:\n{log}");
    let at = |line: &str| log.find(line).unwrap_or_else(|| panic!("the log has no {line:?}:\n{log}"));
    let (stopped, sent, closed) = (at("[Shutdown] stop signal"), at("[transcribe] sent"), at("[Shutdown] sessions closed"));
    assert!(stopped < sent, "the request was answered before the stop, so it was not in flight:\n{log}");
    assert!(sent < closed, "sessions closed was logged before the answer went out:\n{log}");
    assert!(!log.contains("sessions still open"), "{log}");

    let module_dir = server.module_dir.clone();
    drop(server);
    let _ = std::fs::remove_dir_all(&module_dir);
}
