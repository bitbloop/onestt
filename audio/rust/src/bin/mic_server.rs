//! `mic_server`: the one process on this machine that opens the microphone.
//!
//! The cpal device, the real-time ring, Silero on each frame and the assembly of an
//! utterance all run here; the socket carries an utterance as one segment, a long one
//! past `MAX_SEGMENT_SAMPLES` as consecutive segments, and never a frame stream, so the
//! real-time path stays in this process. A second process opening the device gets
//! silence on Windows (docs/history.md, section "Two singletons, and why the servers are
//! the shape they are"), so every other process subscribes. The device opens with the
//! first subscriber and closes with the last ([`audio_core::hub`]).
//!
//! ## Protocol
//!
//! The frames are `audio_core::protocol`'s; this file puts them on a socket. The wire is
//! docs/protocol.md, section "The audio socket".
//!
//! ## Running
//!
//! ```text
//! cargo run --release --features server --bin mic_server --manifest-path rust/Cargo.toml
//! ```
//! from `audio/`. The binary finds its module from its own path, never from the working
//! directory; the header of `mic_server.toml` has the lookup order and the
//! `MIC_SERVER__*` overrides.
//!
//! Ctrl-C, SIGTERM or Ctrl-Break ends each session with a close frame, code 1001, then
//! releases the device before the process exits. A subscriber that stopped reading holds
//! its session until `server_core::SHUTDOWN_GRACE_S` runs out, the log says so, and the
//! device is released all the same.

use std::io::IsTerminal as _;
use std::net::SocketAddr;
use std::sync::Arc;

use axum::{Extension, Router};
use axum::extract::connect_info::ConnectInfo;
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade, close_code};
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header::ORIGIN};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use futures_util::{SinkExt, StreamExt};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, oneshot};
use tracing::{error, info, warn};

use audio_core::event::VadEvent;
use audio_core::host::{ServerConfig, config_path};
use audio_core::hub::{Delivery, Hub, Subscription};
use audio_core::mic::samples_to_bytes;
use audio_core::protocol::{ClientFrame, InputDevice, ServerFrame};
use audio_core::vad::check_framing;
use server_core::{SessionStop, Sessions, close_sessions, shutdown_signal};

/// Depth of the session's own event queue, between the hub and this socket.
const SESSION_QUEUE: usize = 8;

// ───────────────────────────── frames ─────────────────────────────

/// The `ready` frame for the configuration this hub runs on, sent when a client
/// connects. What each field means is on `audio_core::protocol::Ready`.
fn ready_frame(hub: &Hub) -> ServerFrame {
    ServerFrame::ready(&hub.config)
}

fn devices_frame(hub: &Hub) -> ServerFrame {
    ServerFrame::Devices {
        devices: hub
            .devices()
            .into_iter()
            .map(|(name, is_default)| InputDevice { name, is_default })
            .collect(),
        current: hub.current_device(),
    }
}

// ───────────────────────────── session ─────────────────────────────

/// One client's attachment to the microphone, for as long as its socket is open.
struct Attachment {
    sub: Subscription,
    forwarder: tokio::task::JoinHandle<()>,
}

impl Attachment {
    /// Stop forwarding and drop the subscription, which closes the device if this was
    /// the last subscriber. A disconnect without `unsubscribe` ends here too.
    fn end(self) {
        self.forwarder.abort();
    }
}

/// What a session's queue carries: what the hub delivered to its subscriber, events and
/// the answer to its `so_far`, then `Detached` with the subscription's id once the hub has
/// dropped that subscriber. The id lets a session that has attached again since tell an
/// earlier subscription's end, still queued, from its own.
enum FromHub {
    Delivered(Delivery),
    Detached(u64),
}

/// Copy one subscriber's hub channel into its session's queue. The hub ends a subscriber
/// by dropping its sender, which the session cannot see on its own queue, since it holds
/// a sender to that queue for its whole life; so the end goes on after the deliveries.
async fn forward(mut events: mpsc::Receiver<Delivery>, out: mpsc::Sender<FromHub>, id: u64) {
    while let Some(d) = events.recv().await {
        if out.send(FromHub::Delivered(d)).await.is_err() {
            return;
        }
    }
    let _ = out.send(FromHub::Detached(id)).await;
}

/// A browser sends `Origin` on every WebSocket handshake and no client of this socket
/// does, so a handshake carrying one is a web page reaching the microphone through a
/// browser on this machine, and is refused before it upgrades.
async fn ws_handler(
    ws: WebSocketUpgrade,
    headers: HeaderMap,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    State(hub): State<Arc<Hub>>,
    Extension(stop): Extension<SessionStop>,
) -> Response {
    if let Some(origin) = headers.get(ORIGIN) {
        warn!("[Session] {} refused: the handshake carries Origin {:?}", peer, origin);
        return StatusCode::FORBIDDEN.into_response();
    }
    ws.on_upgrade(move |socket| session(socket, peer.to_string(), hub, stop)).into_response()
}

/// One client, subscribed or not. On a stop it sends a close frame and ends as on any
/// other end, its subscription with it; it holds `stop` until then, which is what the
/// serve task waits on.
async fn session(socket: WebSocket, peer: String, hub: Arc<Hub>, mut stop: SessionStop) {
    let (mut tx, mut rx) = socket.split();
    info!("[Session] {} connected", peer);
    if send(&mut tx, &ready_frame(&hub)).await.is_err() {
        return;
    }

    // The session's queue lives for the whole session, subscribed or not, so the select
    // below never borrows an Option: attaching starts a forwarder into it, which also
    // carries the hub dropping the subscriber, and the session closes on that.
    let (ev_tx, mut ev_rx) = mpsc::channel::<FromHub>(SESSION_QUEUE);
    let mut attached: Option<Attachment> = None;

    loop {
        tokio::select! {
            // The stop first: an utterance or a request waiting behind it would hold the
            // session past the stop.
            biased;
            _ = stop.stopping() => {
                let away = CloseFrame { code: close_code::AWAY, reason: "the server is stopping".into() };
                let _ = tx.send(Message::Close(Some(away))).await;
                break;
            }
            incoming = rx.next() => {
                let Some(Ok(msg)) = incoming else { break };
                let reply = match msg {
                    Message::Text(text) => match ClientFrame::parse_text(&text) {
                        Some(ClientFrame::Subscribe { device }) => {
                            if attached.is_some() {
                                ServerFrame::Error { message: "already subscribed".into() }
                            } else {
                                match hub.subscribe(&peer, device.as_deref()) {
                                    Ok((sub, events)) => {
                                        let forwarder =
                                            tokio::spawn(forward(events, ev_tx.clone(), sub.id()));
                                        attached = Some(Attachment { sub, forwarder });
                                        ServerFrame::Subscribed {
                                            device: hub.current_device(),
                                            subscribers: hub.subscriber_count(),
                                        }
                                    }
                                    Err(e) => ServerFrame::Error {
                                        message: format!("cannot open the microphone: {e}"),
                                    },
                                }
                            }
                        }
                        Some(ClientFrame::Unsubscribe) => {
                            if let Some(a) = attached.take() { a.end(); }
                            ServerFrame::Unsubscribed
                        }
                        Some(ClientFrame::ListDevices) => devices_frame(&hub),
                        Some(ClientFrame::SetDevice { device }) => {
                            match hub.set_device(device.as_deref()) {
                                Ok(()) => ServerFrame::Device { device: hub.current_device() },
                                Err(e) => ServerFrame::Error {
                                    message: format!("cannot switch to that device: {e}"),
                                },
                            }
                        }
                        Some(ClientFrame::Stop) => break,
                        // Answered off the queue as `partial`, behind every segment the
                        // hub delivered before it.
                        Some(ClientFrame::SoFar) => match &attached {
                            Some(a) => {
                                hub.ask_so_far(a.sub.id());
                                continue;
                            }
                            None => ServerFrame::Error {
                                message: "so_far needs a subscription: nothing is being \
                                          recorded for this session".into(),
                            },
                        },
                        None => continue,
                    },
                    Message::Close(_) => break,
                    // Nothing a client sends is binary. Answered, because silence would
                    // read as the server having taken it.
                    Message::Binary(_) => ServerFrame::Error {
                        message: "this server sends audio, it does not take any".into(),
                    },
                    _ => continue,
                };
                if send(&mut tx, &reply).await.is_err() {
                    break;
                }
            }
            queued = ev_rx.recv() => {
                let Some(queued) = queued else { continue };
                let sent = match queued {
                    FromHub::Detached(id) => {
                        if attached.as_ref().is_some_and(|a| a.sub.id() == id) {
                            warn!("[Session] {} closed: the hub detached its subscriber", peer);
                            break;
                        }
                        continue;
                    }
                    FromHub::Delivered(Delivery::Event(VadEvent::SpeechStart)) => {
                        send(&mut tx, &ServerFrame::SpeechStart).await
                    }
                    FromHub::Delivered(Delivery::Event(VadEvent::SpeechEnd { samples })) => {
                        let header = ServerFrame::Segment { samples: samples.len() };
                        send_audio(&mut tx, &header, &samples).await
                    }
                    FromHub::Delivered(Delivery::SoFar(samples)) => {
                        let header = ServerFrame::Partial { samples: samples.len() };
                        send_audio(&mut tx, &header, &samples).await
                    }
                };
                if sent.is_err() {
                    break;
                }
            }
        }
    }

    if let Some(a) = attached.take() {
        a.end();
    }
    info!("[Session] {} disconnected", peer);
}

async fn send<S>(tx: &mut S, frame: &ServerFrame) -> Result<(), ()>
where
    S: SinkExt<Message> + Unpin,
{
    tx.send(Message::Text(frame.to_value().to_string().into()))
        .await
        .map_err(|_| ())
}

/// Header, then payload, with nothing between them: the header tells the client the next
/// binary frame is audio and its length.
async fn send_audio<S>(tx: &mut S, header: &ServerFrame, samples: &[i16]) -> Result<(), ()>
where
    S: SinkExt<Message> + Unpin,
{
    send(tx, header).await?;
    tx.send(Message::Binary(samples_to_bytes(samples).into())).await.map_err(|_| ())
}

// ───────────────────────────── main ─────────────────────────────

/// Serves `/ws` until `stop`, then closes the sessions axum leaves running and returns once
/// the last has ended.
async fn serve(listener: TcpListener, hub: Arc<Hub>, stop: oneshot::Receiver<()>) -> std::io::Result<()> {
    let sessions = Sessions::new();
    let app = Router::new()
        .route("/ws", get(ws_handler))
        .layer(Extension(sessions.session()))
        .with_state(hub);
    let served = axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>())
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
    let audio = cfg.audio;
    info!("config {}", config_path());
    // Refused before the hub and the bind: bound, it would declare this framing in `ready`
    // and open the microphone on every subscribe under no VAD, or under one reading part
    // of each frame, while a client's auto-start reported it up.
    if let Err(e) = check_framing(audio.sample_rate, audio.mic_chunk_samples as usize) {
        error!("audio.sample_rate and audio.mic_chunk_samples: {}", e);
        std::process::exit(1);
    }
    let hub = Hub::new(audio, cfg.initial_device());
    // The pre-roll is the audio from before the VAD's onset, sent in front of each
    // utterance.
    info!("framing {}Hz, {} samples/frame ({}ms), pre-roll {}f ({:.0}ms), \
           silence {}ms ({}f), min speech {}ms ({}f), threshold {:.2}",
          audio.sample_rate, audio.mic_chunk_samples, audio.ms_per_frame(),
          audio.preroll_frames, audio.preroll_ms(),
          audio.vad_silence_ms, audio.silence_frames_needed(),
          audio.vad_min_speech_ms, audio.min_speech_frames(),
          audio.vad_speech_threshold);
    let device_list = hub.devices();
    if device_list.is_empty() {
        error!("this machine reports no input devices — every subscribe will fail");
    } else {
        for (name, is_default) in &device_list {
            info!("input device: {}{}", name, if *is_default { " (default)" } else { "" });
        }
    }

    let addr = server_core::addr(&cfg.host, cfg.port);
    let listener = TcpListener::bind(&addr).await?;
    // The bound address, not the configured one: under port 0 only the socket knows it.
    let url = server_core::ws_url(&listener.local_addr()?.to_string());
    info!("mic_server listening on {} — the microphone opens with the first subscriber, \
           not now", url);

    let (stop_tx, stop_rx) = oneshot::channel::<()>();
    let server = tokio::spawn(serve(listener, hub.clone(), stop_rx));

    shutdown_signal().await;
    close_sessions(stop_tx, server).await;
    // Each session released the device as its Subscription dropped; this covers a
    // session still closing when the grace period ran out.
    hub.shutdown();
    info!("[Shutdown] done");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use audio_core::AudioConfig;
    use audio_core::protocol::PROTOCOL;

    /// The numbers on `ready` are the running hub's; the frames themselves are tested in
    /// `audio_core::protocol`.
    #[test]
    fn ready_declares_the_numbers_this_hub_is_actually_running_on() {
        let c = AudioConfig { sample_rate: 48000, vad_silence_ms: 2300, ..AudioConfig::default() };
        let hub = Hub::new(c, None);
        let ServerFrame::Ready(r) = ready_frame(&hub) else { panic!("a greeting") };
        assert_eq!(r.framing(), c);
        assert_eq!(r.protocol, PROTOCOL);
    }

    #[test]
    fn devices_frame_names_the_current_device() {
        let hub = Hub::new(AudioConfig::default(), Some("Headset".into()));
        let ServerFrame::Devices { current, .. } = devices_frame(&hub) else {
            panic!("a device list")
        };
        assert_eq!(current.as_deref(), Some("Headset"));
        // The list is an array even on a machine with no microphone.
        assert!(devices_frame(&hub).to_value()["devices"].is_array());
    }

    /// No device is opened: a channel stands for the one the hub holds the sender of, and
    /// the test keeps a sender to the session queue as the session does, so the end can
    /// only reach the queue as `Detached`.
    #[tokio::test]
    async fn the_forwarder_passes_the_events_on_and_then_the_hub_dropping_the_subscriber() {
        let (hub_tx, hub_rx) = mpsc::channel(4);
        let (session_tx, mut queue) = mpsc::channel(SESSION_QUEUE);
        let forwarder = tokio::spawn(forward(hub_rx, session_tx.clone(), 7));

        hub_tx.send(Delivery::Event(VadEvent::SpeechStart)).await.unwrap();
        hub_tx.send(Delivery::Event(VadEvent::SpeechEnd { samples: vec![1, -2, 3] })).await.unwrap();
        hub_tx.send(Delivery::SoFar(vec![4, 5])).await.unwrap();
        drop(hub_tx);
        forwarder.await.unwrap();

        let Ok(FromHub::Delivered(first)) = queue.try_recv() else { panic!("an event") };
        assert_eq!(first, Delivery::Event(VadEvent::SpeechStart));
        let Ok(FromHub::Delivered(second)) = queue.try_recv() else { panic!("an event") };
        assert_eq!(second, Delivery::Event(VadEvent::SpeechEnd { samples: vec![1, -2, 3] }));
        let Ok(FromHub::Delivered(third)) = queue.try_recv() else { panic!("an answer") };
        assert_eq!(third, Delivery::SoFar(vec![4, 5]), "the answer rides the same queue");
        let Ok(FromHub::Detached(id)) = queue.try_recv() else { panic!("the end") };
        assert_eq!(id, 7);
        assert!(queue.try_recv().is_err(), "nothing after the end");
    }

    /// A server as `main` runs it, on any free local port, and the sender that stops it.
    async fn served() -> (SocketAddr, oneshot::Sender<()>, tokio::task::JoinHandle<std::io::Result<()>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (stop, stopped) = oneshot::channel();
        let server = tokio::spawn(serve(listener, Hub::new(AudioConfig::default(), None), stopped));
        (addr, stop, server)
    }

    /// One upgrade request to `/ws` on `addr`: the response's status line, the stream, and
    /// the bytes read past the response's head, which are the first frames. Raw bytes,
    /// because the `server` feature links no WebSocket client.
    async fn handshake(addr: SocketAddr, origin: Option<&str>) -> (String, tokio::net::TcpStream, Vec<u8>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut request = format!(
            "GET /ws HTTP/1.1\r\nHost: {addr}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
             Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n"
        );
        if let Some(o) = origin {
            request.push_str(&format!("Origin: {o}\r\n"));
        }
        request.push_str("\r\n");
        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut reply = Vec::new();
        let mut chunk = [0u8; 512];
        let head = loop {
            if let Some(end) = reply.windows(4).position(|w| w == b"\r\n\r\n") {
                break end + 4;
            }
            let n = stream.read(&mut chunk).await.unwrap();
            assert!(n > 0, "the server closed before the end of its response head");
            reply.extend_from_slice(&chunk[..n]);
        };
        let status = String::from_utf8_lossy(&reply[..head]).lines().next().unwrap().to_string();
        (status, stream, reply[head..].to_vec())
    }

    /// The next frame on an upgraded stream, as RFC 6455 has a server send it, unmasked:
    /// its opcode and payload. `buffered` holds what was read past the last frame.
    async fn next_frame(stream: &mut tokio::net::TcpStream, buffered: &mut Vec<u8>) -> (u8, Vec<u8>) {
        use tokio::io::AsyncReadExt;
        /// The opcode, where the payload starts and its length, once the head is all read.
        fn head(bytes: &[u8]) -> Option<(u8, usize, usize)> {
            let short = *bytes.get(1)?;
            assert_eq!(short & 0x80, 0, "a server frame is not masked");
            let (at, len) = match short & 0x7f {
                126 => (4, u16::from_be_bytes(bytes.get(2..4)?.try_into().ok()?) as usize),
                127 => (10, u64::from_be_bytes(bytes.get(2..10)?.try_into().ok()?) as usize),
                len => (2, len as usize),
            };
            Some((bytes[0] & 0x0f, at, len))
        }
        loop {
            if let Some((opcode, at, len)) = head(buffered) {
                if buffered.len() >= at + len {
                    let payload = buffered[at..at + len].to_vec();
                    buffered.drain(..at + len);
                    return (opcode, payload);
                }
            }
            let mut chunk = [0u8; 512];
            let n = stream.read(&mut chunk).await.unwrap();
            assert!(n > 0, "the server closed the stream inside a frame");
            buffered.extend_from_slice(&chunk[..n]);
        }
    }

    /// One text frame from a client, masked as RFC 6455 has a client send it. Short frames
    /// only, which every request here is.
    async fn send_text(stream: &mut tokio::net::TcpStream, text: &str) {
        use tokio::io::AsyncWriteExt;
        let payload = text.as_bytes();
        assert!(payload.len() < 126, "a short frame");
        let mask = [0x12u8, 0x34, 0x56, 0x78];
        let mut frame = vec![0x81, 0x80 | payload.len() as u8];
        frame.extend_from_slice(&mask);
        frame.extend(payload.iter().enumerate().map(|(i, b)| b ^ mask[i % 4]));
        stream.write_all(&frame).await.unwrap();
    }

    /// A session that never subscribed has no utterance being recorded for it, and its
    /// `so_far` is answered `error`, not left waiting. No device is opened.
    #[tokio::test]
    async fn so_far_before_subscribing_is_answered_error() {
        let (addr, _stop, _server) = served().await;
        let (status, mut stream, mut buffered) = handshake(addr, None).await;
        assert!(status.starts_with("HTTP/1.1 101"), "{status}");
        let (_, ready) = next_frame(&mut stream, &mut buffered).await;
        assert!(String::from_utf8_lossy(&ready).contains("\"ready\""));

        send_text(&mut stream, &ClientFrame::SoFar.to_value().to_string()).await;
        let (opcode, reply) = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            next_frame(&mut stream, &mut buffered),
        )
        .await
        .expect("an answer, not silence");
        assert_eq!(opcode, 1, "a text frame");
        let v: serde_json::Value = serde_json::from_slice(&reply).unwrap();
        let Some(ServerFrame::Error { message }) = ServerFrame::parse(&v) else {
            panic!("an error frame, got {v}")
        };
        assert!(message.contains("subscription"), "{message}");
    }

    /// No device is opened: the refused handshake never reaches a session, and the
    /// accepted one sends `ready` and is dropped before it subscribes.
    #[tokio::test]
    async fn a_handshake_carrying_an_origin_is_refused() {
        let (addr, _stop, _server) = served().await;
        let (refused, ..) = handshake(addr, Some("http://evil.example")).await;
        assert!(refused.starts_with("HTTP/1.1 403"), "{refused}");
        let (accepted, ..) = handshake(addr, None).await;
        assert!(accepted.starts_with("HTTP/1.1 101"), "{accepted}");
    }

    /// A stop ends an open session with a close frame, code 1001, and the serve task with
    /// it, inside the grace. No device is opened: the session never subscribes.
    #[tokio::test]
    async fn a_stop_closes_an_open_session_with_a_close_frame() {
        let (addr, stop, server) = served().await;
        let (status, mut stream, mut buffered) = handshake(addr, None).await;
        assert!(status.starts_with("HTTP/1.1 101"), "{status}");
        let (opcode, ready) = next_frame(&mut stream, &mut buffered).await;
        assert_eq!(opcode, 1, "a text frame first");
        assert!(String::from_utf8_lossy(&ready).contains("\"ready\""), "{}", String::from_utf8_lossy(&ready));

        let grace = std::time::Duration::from_secs(server_core::SHUTDOWN_GRACE_S);
        let t0 = std::time::Instant::now();
        close_sessions(stop, server).await;
        assert!(t0.elapsed() < grace, "close_sessions waited out the grace: {:?}", t0.elapsed());

        // Bounded, so a session the stop never reached fails here instead of hanging.
        let (opcode, payload) = tokio::time::timeout(grace, next_frame(&mut stream, &mut buffered))
            .await
            .expect("a frame after the stop");
        assert_eq!(opcode, 8, "a close frame next, payload {payload:?}");
        assert_eq!(u16::from_be_bytes([payload[0], payload[1]]), 1001, "{payload:?}");
    }
}
