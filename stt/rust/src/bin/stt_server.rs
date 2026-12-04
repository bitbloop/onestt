//! `stt_server`: PCM in over a WebSocket, text out.
//!
//! It transcribes a complete utterance and nothing more; the RMS floor, echo screening and
//! trigger word belong to the caller holding the conversation. Config, paths, worker
//! bring-up (start the worker, read its `hello`, warm the model) and shutdown are
//! `stt_core::host`; this file is the WebSocket transport and the process lifecycle.
//!
//! The frames are `stt_core::protocol`; `docs/protocol.md`, section The STT socket, has
//! them on the wire. `stt/README.md`, section Running the server, has the run line, the
//! config lookup, the `STT_SERVER__*` overrides and the shutdown order.

use std::io::IsTerminal as _;
use std::ops::RangeInclusive;
use std::sync::Arc;

use axum::{Extension, Router};
use axum::extract::State;
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade, close_code};
use axum::http::{HeaderMap, StatusCode, header::ORIGIN};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use futures_util::{SinkExt, StreamExt};
use tracing::{error, info, warn};

use stt_core::host::{
    ServerConfig, SttHost, check_interpreter, check_worker_script, config_path, stop_worker,
    take_ready_worker,
};
use stt_core::pipeline::transcribe_pcm;
use stt_core::protocol::{ClientFrame, MAX_PCM_BYTES, ServerFrame};
use server_core::timing::Handling;
use server_core::{SessionStop, Sessions, close_sessions, shutdown_signal};
use tokio::net::TcpListener;
use tokio::sync::oneshot;

/// Loads the model while holding the worker slot. A model or quantization that cannot
/// run on the CPU fails here, at startup, and is logged.
async fn warmup(state: Arc<SttHost>) {
    let mut slot = state.worker.lock().await;
    match take_ready_worker(&state, &mut slot, "Startup").await {
        Ok(worker) => *slot = Some(worker),
        Err(e) => warn!("[Startup] {}", e),
    }
}

// ───────────────────────────── session ─────────────────────────────

/// The rates a `transcribe` header may state. The worker resamples to 16 kHz, so the floor
/// holds what it allocates to twice the samples sent; 192 kHz is the highest rate capture
/// hardware records at.
const SAMPLE_RATES: RangeInclusive<u32> = 8000..=192000;

/// Why `rate` is not one this server takes, or `Ok(())`. `key` names where the rate was
/// read: the header's field on a request, the config key at startup.
fn check_rate(key: &str, rate: u32) -> Result<(), String> {
    if SAMPLE_RATES.contains(&rate) {
        return Ok(());
    }
    Err(format!("{key} {rate} Hz is outside the {}-{} Hz this server takes",
                SAMPLE_RATES.start(), SAMPLE_RATES.end()))
}

/// The frame a client gets on attach: the rate to capture at and the language the model
/// is asked for, so a client keeps no copy of either.
fn ready_frame(state: &SttHost) -> serde_json::Value {
    ServerFrame::ready(state.stt.sample_rate, state.stt.language.clone()).to_value()
}

/// One transcription, from the bytes on the wire to the reply frame.
///
/// A rate outside [`SAMPLE_RATES`] is answered before the worker slot is locked, so it
/// reaches no worker and costs none.
///
/// The worker slot is locked for the call, which serialises clients. A worker that failed
/// is not parked, so the next request runs bring-up again and pays one model load:
///
/// * one that died mid-request was respawned by `ManagedWorker`'s retry with no model
///   loaded and no warmup, and the retry, which loads the model, failed; yet
///   `is_running()` is true, so `take_ready_worker` would reuse it unchecked;
/// * one that timed out still has a `done` line coming, which the next request would read
///   as its own answer.
async fn transcribe_reply(
    state: &SttHost,
    pcm: &[u8],
    sample_rate: u32,
    clock: &Handling,
) -> serde_json::Value {
    if let Err(message) = check_rate("sample_rate", sample_rate) {
        let mut reply = ServerFrame::Error { message }.to_value();
        clock.stamp(&mut reply);
        return reply;
    }
    // The turn, the id a client mints for its requests, is the client's text: escaped, it
    // cannot forge a log line or reach a terminal as a control sequence. The reply carries
    // it unchanged.
    let tag = clock.tag().escape_debug();
    let samples = pcm.len() / 2;
    let seconds = samples as f64 / sample_rate as f64;
    info!("[{}] [transcribe] recv {:.1}s of audio @{}Hz", tag, seconds, sample_rate);

    // The clock is already running, so the wait for the lock counts as queue time.
    let mut slot = state.worker.lock().await;
    let queued_ms = clock.elapsed_ms();
    let mut worker = match take_ready_worker(state, &mut slot, "transcribe").await {
        Ok(w) => w,
        Err(e) => {
            let mut reply = ServerFrame::Error { message: e }.to_value();
            clock.stamp(&mut reply);
            return reply;
        }
    };
    let t0 = std::time::Instant::now();
    let mut reply = match transcribe_pcm(&mut worker, pcm, sample_rate).await {
        Ok(text) => {
            info!("[{}] [transcribe] sent {} chars — {}ms queued + {}ms model",
                  tag, text.len(), queued_ms, t0.elapsed().as_millis());
            *slot = Some(worker);
            ServerFrame::Text { text }.to_value()
        }
        Err(e) => {
            warn!("[{}] [transcribe] {} — dropping the worker so the next request rebuilds it",
                  tag, e);
            worker.shutdown().await;
            ServerFrame::Error { message: format!("transcription failed: {e}") }.to_value()
        }
    };
    // Timestamps go on beside the payload, never into it — see `server_core::timing`.
    clock.stamp(&mut reply);
    reply
}

/// A browser sends `Origin` on every handshake and no client of this socket sends one, so
/// a handshake carrying it is a web page acting through the browser and is refused.
async fn ws_handler(
    headers: HeaderMap,
    ws: WebSocketUpgrade,
    State(state): State<Arc<SttHost>>,
    Extension(stop): Extension<SessionStop>,
) -> Response {
    if let Some(origin) = headers.get(ORIGIN) {
        warn!("refused a handshake from origin {:?}", origin);
        return StatusCode::FORBIDDEN.into_response();
    }
    ws.max_frame_size(MAX_PCM_BYTES)
        .max_message_size(MAX_PCM_BYTES)
        .on_upgrade(move |socket| session(socket, state, stop))
}

/// One client, one message at a time. One loop is enough: nothing streams or is
/// cancelled, so no frame needs reading while a request is in flight.
///
/// A stop is seen between requests, never inside one: a transcription whose audio was read
/// is answered first, then the client gets a close frame. The session holds `stop` until it
/// returns, which is what the serve task waits on.
async fn session(socket: WebSocket, state: Arc<SttHost>, mut stop: SessionStop) {
    let (mut tx, mut rx) = socket.split();
    info!("client connected");
    if send(&mut tx, ready_frame(&state)).await.is_err() {
        return;
    }

    // The rate and turn of the last header, taken by the next binary frame, so each
    // header serves one transcription.
    let mut pending: Option<(u32, Option<String>)> = None;

    loop {
        // The stop first: a frame waiting behind it would start a request the stop cuts.
        let msg = tokio::select! {
            biased;
            _ = stop.stopping() => {
                let away = CloseFrame { code: close_code::AWAY, reason: "the server is stopping".into() };
                let _ = tx.send(Message::Close(Some(away))).await;
                break;
            }
            msg = rx.next() => match msg {
                Some(Ok(msg)) => msg,
                _ => break,
            },
        };
        let reply = match msg {
            Message::Text(text) => match ClientFrame::parse_text(&text) {
                Some(ClientFrame::Transcribe { sample_rate, turn }) => {
                    pending = Some((sample_rate.unwrap_or(state.stt.sample_rate), turn));
                    continue;
                }
                Some(ClientFrame::Stop) => break,
                None => continue,
            },
            Message::Binary(pcm) => match pending.take() {
                // The clock starts when the audio arrives, not at the header.
                Some((rate, turn)) => {
                    let clock = Handling::for_turn(turn);
                    transcribe_reply(&state, &pcm, rate, &clock).await
                }
                // Answered, because the client is waiting for a reply.
                None => ServerFrame::Error {
                    message: "audio arrived without a transcribe header — \
                              send {\"type\":\"transcribe\"} first"
                        .into(),
                }
                .to_value(),
            },
            Message::Close(_) => break,
            _ => continue,
        };
        if send(&mut tx, reply).await.is_err() {
            break;
        }
    }
    info!("client disconnected");
}

async fn send<S>(tx: &mut S, value: serde_json::Value) -> Result<(), ()>
where
    S: SinkExt<Message> + Unpin,
{
    match serde_json::to_string(&value) {
        Ok(s) => tx.send(Message::Text(s.into())).await.map_err(|_| ()),
        Err(e) => {
            warn!("failed to serialize {}: {}", value, e);
            Ok(())
        }
    }
}

// ───────────────────────────── main ─────────────────────────────

/// Serves `/ws` until `stop`, then closes the sessions axum leaves running and returns once
/// the last has ended.
async fn serve(
    listener: TcpListener,
    state: Arc<SttHost>,
    stop: oneshot::Receiver<()>,
) -> std::io::Result<()> {
    let sessions = Sessions::new();
    let app = Router::new()
        .route("/ws", get(ws_handler))
        .layer(Extension(sessions.session()))
        .with_state(state);
    let served = axum::serve(listener, app)
        .with_graceful_shutdown(async { let _ = stop.await; })
        .await;
    sessions.close().await;
    served
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Colour only on a terminal: a client usually starts this process with its stdout
    // redirected to a log file.
    tracing_subscriber::fmt()
        .with_ansi(std::io::stdout().is_terminal())
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info".into()),
        )
        .init();

    let cfg = ServerConfig::load()?;
    let state = Arc::new(SttHost::new(&cfg));
    info!("module {} | worker {} | config {}",
          state.paths.module_dir.display(),
          state.paths.worker_script.display(),
          config_path());
    info!("stt {} on cpu ({}) | {} @ {}Hz",
          state.stt.model, state.stt.compute_type,
          state.stt.language, state.stt.sample_rate);
    // Refused before binding: bound, it would answer every request with a spawn failure,
    // or declare in `ready` a rate it refuses on every request that takes it, while a
    // client's auto-start reported it up.
    for refusal in [
        check_worker_script(&state.paths),
        check_interpreter(&cfg.python_exe),
        check_rate("stt.sample_rate", state.stt.sample_rate),
    ] {
        if let Err(e) = refusal {
            error!("{}", e);
            std::process::exit(1);
        }
    }

    // Bind before warming, so a client that connects during the model load waits on the
    // worker lock instead of being refused.
    let addr = server_core::addr(&cfg.host, cfg.port);
    let listener = TcpListener::bind(&addr).await?;
    // The bound address, not the configured one: under port 0 only the socket knows it.
    let url = server_core::ws_url(&listener.local_addr()?.to_string());
    info!("stt_server listening on {} (warming)", url);

    tokio::spawn(warmup(state.clone()));

    // A channel drives the graceful shutdown, so the grace period runs from the signal
    // and not from the start of `serve`.
    let (stop_tx, stop_rx) = oneshot::channel::<()>();
    let server = tokio::spawn(serve(listener, state.clone(), stop_rx));

    shutdown_signal().await;
    close_sessions(stop_tx, server).await;
    stop_worker(&state).await;
    info!("[Shutdown] done");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::path::PathBuf;
    use stt_core::config::SttConfig;
    use stt_core::host::bring_up;
    use stt_core::pipeline::{SttWorker, encode_i16_le};
    use stt_core::protocol::PROTOCOL;

    fn tests_dir() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests")
    }

    /// A host wired to the mock worker, with no worker parked, so the first request
    /// brings one up.
    fn host() -> Arc<SttHost> {
        let mut state = SttHost::new(&ServerConfig { python_exe: "python".into(), ..Default::default() });
        state.paths.worker_script = tests_dir().join("mock_worker_stt.py");
        state.paths.python_dir = tests_dir();
        Arc::new(state)
    }

    /// A request clock with no turn.
    fn turn() -> Handling {
        Handling::now()
    }

    #[tokio::test]
    async fn a_transcription_answers_with_text_and_parks_the_worker_back() {
        let state = host();
        let reply = transcribe_reply(&state, &encode_i16_le(&[0, 1, 2, 3]), 16000, &turn()).await;
        assert_eq!(reply["type"], "text");
        // The mock reports what it received: four int16 samples arrived as four float32
        // values at the header's rate.
        assert_eq!(reply["text"], "heard 4 samples at 16000Hz");
        assert!(state.worker.lock().await.is_some(), "the worker must go back in the slot");

        // The next request reuses it.
        let again = transcribe_reply(&state, &encode_i16_le(&[0; 10]), 16000, &turn()).await;
        assert_eq!(again["text"], "heard 10 samples at 16000Hz");
    }

    /// The header's rate reaches the worker, which resamples from it.
    #[tokio::test]
    async fn the_headers_sample_rate_reaches_the_worker() {
        let state = host();
        let reply = transcribe_reply(&state, &encode_i16_le(&[0; 3]), 48000, &turn()).await;
        assert_eq!(reply["text"], "heard 3 samples at 48000Hz");
    }

    /// A rate outside the range never reaches the worker, which would resample to 16 kHz
    /// from it: the client gets a stamped error and the parked worker stays parked. The
    /// mock answers any rate with text, so an `error` here is the server's refusal.
    #[tokio::test]
    async fn a_rate_outside_the_range_is_refused_and_the_worker_kept() {
        let state = host();
        let parked = transcribe_reply(&state, &encode_i16_le(&[0; 4]), 16000, &turn()).await;
        assert_eq!(parked["type"], "text", "a worker is parked before the refusals: {parked}");

        for rate in [0, 1, 7999, 192001] {
            let reply = transcribe_reply(&state, &encode_i16_le(&[0; 4]), rate, &turn()).await;
            assert_eq!(reply["type"], "error", "rate {rate}: {reply}");
            let message = reply["message"].as_str().unwrap();
            assert!(message.contains(&format!("sample_rate {rate} Hz")), "{message}");
            assert!(reply["t_sent"].as_u64().is_some(), "a refusal is stamped: {reply}");
            assert!(state.worker.lock().await.is_some(), "rate {rate} took the parked worker");
        }
        for rate in [8000, 192000] {
            let reply = transcribe_reply(&state, &encode_i16_le(&[0; 4]), rate, &turn()).await;
            assert_eq!(reply["text"], format!("heard 4 samples at {rate}Hz"));
        }
    }

    /// A header rate too large for 32 bits is refused naming the range, and reaches no
    /// worker; read as its low 32 bits, 4294983296 would be 16000 and pass.
    #[tokio::test]
    async fn a_header_rate_too_large_for_32_bits_is_refused() {
        let Some(ClientFrame::Transcribe { sample_rate: Some(rate), .. }) =
            ClientFrame::parse_text(r#"{"type":"transcribe","sample_rate":4294983296}"#)
        else {
            panic!("a header stating a rate")
        };
        let e = check_rate("sample_rate", rate).expect_err("a rate past the range");
        assert!(e.contains("8000-192000"), "{e}");

        let state = host();
        let reply = transcribe_reply(&state, &encode_i16_le(&[0; 4]), rate, &turn()).await;
        assert_eq!(reply["type"], "error", "{reply}");
        assert!(state.worker.lock().await.is_none(), "a worker was brought up for it");
    }

    /// An empty frame is answered with empty `text`, not an error.
    #[tokio::test]
    async fn an_empty_transcript_is_text_not_an_error() {
        let state = host();
        // `transcribe_pcm` answers an empty frame without asking the worker.
        let reply = transcribe_reply(&state, &[], 16000, &turn()).await;
        assert_eq!(reply["type"], "text");
        assert_eq!(reply["text"], "");
    }

    /// A worker that hears nothing answers `text`, not `error`.
    #[tokio::test]
    async fn a_worker_that_hears_nothing_still_answers_text() {
        let state = host();
        let mut w = SttWorker::new(
            "python",
            &state.paths.worker_script.to_string_lossy(),
            vec![("MOCK_STT_EMPTY".into(), "1".into())],
        );
        assert!(bring_up(&state, &mut w, "Test").await);
        *state.worker.lock().await = Some(w);

        let reply = transcribe_reply(&state, &encode_i16_le(&[7; 5]), 16000, &turn()).await;
        assert_eq!(reply["type"], "text");
        assert_eq!(reply["text"], "");
    }

    /// A model that cannot load is an error, so a caller can tell a broken STT from
    /// silence: the transcriber refuses the load, the warmup returns `ok: false`, and
    /// bring-up fails.
    #[tokio::test]
    async fn a_worker_that_cannot_load_its_model_is_reported_not_hidden() {
        let state = host();
        let mut w = SttWorker::new(
            "python",
            &state.paths.worker_script.to_string_lossy(),
            vec![("MOCK_STT_FAIL_WARMUP".into(), "1".into())],
        );
        assert!(!bring_up(&state, &mut w, "Test").await, "a failed model load is not a start");
        assert!(!w.is_running(), "a worker that cannot work must not be left running");
    }

    /// The same failure on the request path: the client gets an error frame.
    #[tokio::test]
    async fn an_unavailable_worker_reaches_the_client_as_an_error() {
        let mut state = SttHost::new(&ServerConfig { python_exe: "python".into(), ..Default::default() });
        state.paths.worker_script = tests_dir().join("no_such_worker.py");
        let state = Arc::new(state);

        let reply = transcribe_reply(&state, &encode_i16_le(&[0; 4]), 16000, &turn()).await;
        assert_eq!(reply["type"], "error");
        assert!(reply["message"].as_str().unwrap().contains("STT unavailable"),
                "{}", reply["message"]);
        assert!(state.worker.lock().await.is_none(), "nothing broken is left parked");
    }

    /// A live worker with no model answers with an error, not empty text. The mock stands
    /// for a worker whose transcriber was never built, and passes its warmup so `bring_up`
    /// parks it: a real one fails its warmup, and reaches a `transcribe` only as a
    /// `ManagedWorker` respawn inside a request, which runs no warmup.
    #[tokio::test]
    async fn a_live_worker_with_no_model_is_an_error_not_silence() {
        let state = host();
        let mut w = SttWorker::new(
            "python",
            &state.paths.worker_script.to_string_lossy(),
            vec![("MOCK_STT_NO_MODEL".into(), "1".into())],
        );
        assert!(bring_up(&state, &mut w, "Test").await, "the process starts and warms fine");
        assert!(w.is_running(), "this is the alive-but-useless case, not a crash");
        *state.worker.lock().await = Some(w);

        let reply = transcribe_reply(&state, &encode_i16_le(&[7; 5]), 16000, &turn()).await;
        assert_eq!(reply["type"], "error", "'no model' must not be spelled like silence");
        assert!(reply["message"].as_str().unwrap().contains("STT not available"),
                "{}", reply["message"]);
    }

    /// A failed worker is not parked, so the next request runs bring-up again.
    #[tokio::test]
    async fn a_worker_that_failed_is_not_parked_for_the_next_caller() {
        let state = host();
        let mut w = SttWorker::new(
            "python",
            &state.paths.worker_script.to_string_lossy(),
            vec![("MOCK_STT_NO_MODEL".into(), "1".into())],
        );
        assert!(bring_up(&state, &mut w, "Test").await);
        *state.worker.lock().await = Some(w);

        let failed = transcribe_reply(&state, &encode_i16_le(&[7; 5]), 16000, &turn()).await;
        assert_eq!(failed["type"], "error");
        assert!(state.worker.lock().await.is_none(),
                "a worker that cannot transcribe must not be parked");

        // The next request brings up a working worker.
        let reply = transcribe_reply(&state, &encode_i16_le(&[0, 1, 2, 3]), 16000, &turn()).await;
        assert_eq!(reply["type"], "text");
        assert_eq!(reply["text"], "heard 4 samples at 16000Hz");
    }

    #[test]
    fn ready_declares_the_numbers_a_client_would_otherwise_copy() {
        let state = SttHost::new(&ServerConfig::default());
        let r = ready_frame(&state);
        assert_eq!(r["type"], "ready");
        assert_eq!(r["sample_rate"], state.stt.sample_rate);
        assert_eq!(r["language"], state.stt.language);
    }

    /// `ready` declares the protocol version, so a newer client can tell a field this
    /// server does not support from one it left unset.
    #[test]
    fn ready_declares_the_protocol_this_server_speaks() {
        let r = ready_frame(&SttHost::new(&ServerConfig::default()));
        assert_eq!(r["protocol"], PROTOCOL);
    }

    #[test]
    fn ready_declares_what_the_host_is_actually_configured_with() {
        // The configured override is what a client is told, or it would record at a rate
        // the server is not asking for.
        let cfg = ServerConfig {
            stt: SttConfig { sample_rate: 48000, language: "de".into(), ..Default::default() },
            ..Default::default()
        };
        let r = ready_frame(&SttHost::new(&cfg));
        assert_eq!(r["sample_rate"], 48000);
        assert_eq!(r["language"], "de");
    }

    /// Stamping leaves `text` byte-identical: a timestamp inside a transcript would reach
    /// whatever consumes the text, and a voice application would read it aloud.
    #[tokio::test]
    async fn stamping_a_reply_leaves_the_transcript_alone() {
        let state = host();
        let clock = Handling::began(&json!({"type": "transcribe", "turn": "t-42-1"}));
        let reply = transcribe_reply(&state, &encode_i16_le(&[0, 1, 2, 3]), 16000, &clock).await;

        assert_eq!(reply["text"], "heard 4 samples at 16000Hz",
                   "the transcript is byte-identical to what the worker said");
        assert_eq!(reply["turn"], "t-42-1", "the caller's handle comes back untouched");
        let recv = reply["t_recv"].as_u64().expect("t_recv");
        let sent = reply["t_sent"].as_u64().expect("t_sent");
        assert!(sent >= recv, "a reply cannot leave before it arrived: {recv} -> {sent}");
        assert!(recv > 1_577_836_800_000, "epoch millis, not an Instant: {recv}");
    }

    /// An error frame is stamped too: a failed turn is the one whose timings get read.
    #[tokio::test]
    async fn a_failure_is_stamped_like_any_other_reply() {
        let mut state = SttHost::new(&ServerConfig { python_exe: "python".into(), ..Default::default() });
        state.paths.worker_script = tests_dir().join("no_such_worker.py");
        let state = Arc::new(state);
        let clock = Handling::began(&json!({"type": "transcribe", "turn": "t-7-0"}));

        let reply = transcribe_reply(&state, &encode_i16_le(&[0; 4]), 16000, &clock).await;
        assert_eq!(reply["type"], "error");
        assert_eq!(reply["turn"], "t-7-0");
        assert!(reply["t_sent"].as_u64().is_some());
    }
}
