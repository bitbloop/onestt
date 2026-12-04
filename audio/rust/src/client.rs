//! `AudioSubscription`: listen to the microphone without owning it.
//!
//! A subscriber holds no cpal stream, ring buffer, VAD session or framing values. Built
//! with `default-features = false`, it does not link the `capture` code, so it cannot
//! open the one microphone that `mic_server` holds.
//!
//! A client that finds nothing listening starts `mic_server` through
//! `server_core::ensure_started` (server_core/README.md, section "The two rules this crate
//! exists to hold"). Starting the server opens no device.
//!
//! The connection belongs to a task that reconnects and re-subscribes for as long as the
//! handle and its receiver live. A server killed mid-session costs the utterance in
//! flight; the next one arrives on the same receiver, from a server this client restarted
//! if it had to.

use std::path::PathBuf;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt, StreamExt};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async, tungstenite::Message};
use tracing::{debug, info, warn};

use crate::config::{AudioConfig, SERVER_ID};
use crate::event::VadEvent;
use crate::protocol::{ClientFrame, PROTOCOL, ServerFrame};

type Ws = WebSocketStream<MaybeTlsStream<TcpStream>>;
type WsTx = SplitSink<Ws, Message>;
type WsRx = SplitStream<Ws>;

/// How long a request waits for its answer, every `subscribe` included. Short:
/// `list_devices` is a panel waiting on a person's click, not a model load, and a
/// `subscribe` opens the device through the same call a `set_device` does.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// The first wait before trying the server again after the connection dropped. Each
/// failed attempt doubles it, up to the client's start timeout: while a start waited out
/// that timeout, it spaced the spawns of a server that exits at once by as much.
const RECONNECT_DELAY: Duration = Duration::from_secs(2);

/// How to reach the server, and how to start one if it is not there.
#[derive(Debug, Clone)]
pub struct AudioClientConfig {
    /// e.g. `ws://127.0.0.1:41772/ws`.
    pub url: String,
    /// `host:port` used for the cheap "is anything listening" probe.
    pub addr: String,
    /// The `mic_server` binary. `None` disables auto-start: a missing server is then
    /// an error naming what to start, rather than a process appearing unbidden.
    pub exe: Option<PathBuf>,
    /// Working directory for the spawned server. The server finds its module and
    /// `mic_server.toml` from its own executable and the config [`Self::envs`] names,
    /// never from this directory.
    pub workdir: PathBuf,
    /// Environment handed to the spawned server, so it listens where this client looks.
    pub envs: Vec<(String, String)>,
    /// How long to wait for a just-started server to accept connections.
    pub start_timeout: Duration,
    /// Where `start.lock` and the spawned server's log live.
    pub state_dir: PathBuf,
}

impl Default for AudioClientConfig {
    fn default() -> Self {
        Self {
            // From the module's identity, so a client dials the address the server binds.
            url: SERVER_ID.ws_url(),
            addr: SERVER_ID.addr(),
            exe: None,
            workdir: std::env::current_dir().unwrap_or_default(),
            envs: Vec::new(),
            start_timeout: Duration::from_secs(30),
            state_dir: server_core::default_state_dir(&SERVER_ID),
        }
    }
}

impl AudioClientConfig {
    /// The fields the shared bring-up reads, borrowed: `server_core::ensure_started`, which
    /// starts the server under `start.lock` or waits for whoever holds the lock.
    fn bootstrap(&self) -> server_core::Bootstrap<'_> {
        server_core::Bootstrap {
            addr: &self.addr,
            exe: self.exe.as_deref(),
            workdir: &self.workdir,
            envs: &self.envs,
            start_timeout: self.start_timeout,
            state_dir: &self.state_dir,
        }
    }
}

/// The framing the server declared. A shared handle, because the connection task
/// re-reads `ready` on every reconnect and writes it here, so a consumer that asks per
/// segment, each an utterance or a piece of a long one, gets the current server's values.
#[derive(Clone)]
pub struct Framing(Arc<StdMutex<AudioConfig>>);

impl Framing {
    pub fn get(&self) -> AudioConfig {
        *self.0.lock().expect("framing")
    }
    fn set(&self, cfg: AudioConfig) {
        *self.0.lock().expect("framing") = cfg;
    }
}

/// A live attachment to the microphone. Dropping it detaches — and if it was the last
/// subscriber, the device closes on the server.
pub struct AudioSubscription {
    cmd: mpsc::Sender<Cmd>,
    framing: Framing,
}

/// What the handle asks the connection task to do. It carries the channel to answer on,
/// because only the task holds the socket.
struct Cmd {
    frame: ClientFrame,
    reply: Reply,
}

/// Where a request's answer goes: a frame, or the audio a `partial` header announces.
enum Reply {
    Frame(oneshot::Sender<Result<ServerFrame, String>>),
    Audio(oneshot::Sender<Result<Vec<i16>, String>>),
}

impl Reply {
    /// A refusal, or an answer of the other kind, which is the server answering out of
    /// order. A requester that gave up has dropped its receiver.
    fn fail(self, e: String) {
        match self {
            Reply::Frame(r) => { let _ = r.send(Err(e)); }
            Reply::Audio(r) => { let _ = r.send(Err(e)); }
        }
    }
}

impl AudioSubscription {
    /// Attach to the microphone, starting the server first if nothing is listening.
    /// `device` is honoured only if the microphone is closed.
    ///
    /// Returns once the server answers the `subscribe`, with the handle and the event
    /// stream. A greeting this client cannot read, a protocol it does not speak, a
    /// refusal carrying the server's message, or no answer within `REQUEST_TIMEOUT` is the
    /// `Err`. The handle keeps the subscription alive: drop it and the server detaches
    /// this client.
    pub async fn subscribe(
        cfg: &AudioClientConfig,
        device: Option<&str>,
    ) -> Result<(Self, mpsc::Receiver<VadEvent>), String> {
        let framing = Framing(Arc::new(StdMutex::new(AudioConfig::default())));
        let (mut wtx, mut wrx) = connect(cfg).await?;
        read_ready(&mut wrx, &framing).await?;
        attach(&mut wtx, &mut wrx, device).await?;

        let (events_tx, events_rx) = mpsc::channel::<VadEvent>(8);
        let (cmd_tx, cmd_rx) = mpsc::channel::<Cmd>(8);
        let task_cfg = cfg.clone();
        let task_framing = framing.clone();
        let want = device.map(str::to_string);
        tokio::spawn(async move {
            run(task_cfg, want, task_framing, wtx, wrx, events_tx, cmd_rx).await;
        });

        Ok((Self { cmd: cmd_tx, framing }, events_rx))
    }

    /// The framing the server declared, re-read on every reconnect.
    pub fn framing(&self) -> Framing {
        self.framing.clone()
    }

    /// The input devices the server sees, and which one it is holding (or would open).
    pub async fn list_devices(&self) -> Result<(Vec<(String, bool)>, Option<String>), String> {
        device_list(self.request(ClientFrame::ListDevices).await?)
    }

    /// Move the microphone, `None` meaning the system default. This changes it for every
    /// subscriber.
    pub async fn set_device(&self, device: Option<&str>) -> Result<Option<String>, String> {
        chosen_device(
            self.request(ClientFrame::SetDevice { device: device.map(str::to_string) })
                .await?,
        )
    }

    /// The utterance the server is recording, from its onset with its pre-roll, as it
    /// stood when the server's VAD loop read the request; empty when nothing is being
    /// recorded. Every segment the server sent before the answer is on the events
    /// receiver when this returns. A server that predates `so_far` never answers, and
    /// this waits out `REQUEST_TIMEOUT`, so a caller with a deadline of its own bounds it.
    pub async fn ask_so_far(&self) -> Result<Vec<i16>, String> {
        self.ask(ClientFrame::SoFar, Reply::Audio).await
    }

    async fn request(&self, frame: ClientFrame) -> Result<ServerFrame, String> {
        self.ask(frame, Reply::Frame).await
    }

    /// Send `frame` through the connection task and wait for the answer `reply` routes.
    async fn ask<T>(
        &self,
        frame: ClientFrame,
        reply: fn(oneshot::Sender<Result<T, String>>) -> Reply,
    ) -> Result<T, String> {
        let (tx, answer) = oneshot::channel();
        self.cmd
            .send(Cmd { frame, reply: reply(tx) })
            .await
            .map_err(|_| "the audio connection is gone".to_string())?;
        match tokio::time::timeout(REQUEST_TIMEOUT, answer).await {
            Ok(Ok(r)) => r,
            Ok(Err(_)) => Err("the audio connection is gone".into()),
            Err(_) => Err(format!(
                "the mic server did not answer within {}s",
                REQUEST_TIMEOUT.as_secs()
            )),
        }
    }
}

/// The answer to `list_devices`, as the caller's pairs. Anything else on that socket is
/// the connection having gone wrong, not a device list with no devices in it.
fn device_list(frame: ServerFrame) -> Result<(Vec<(String, bool)>, Option<String>), String> {
    match frame {
        ServerFrame::Devices { devices, current } => Ok((
            devices.into_iter().map(|d| (d.name, d.is_default)).collect(),
            current,
        )),
        other => Err(format!("the mic server answered a device list with {other:?}")),
    }
}

/// The answer to `set_device`: what the server actually switched to.
fn chosen_device(frame: ServerFrame) -> Result<Option<String>, String> {
    match frame {
        ServerFrame::Device { device } => Ok(device),
        other => Err(format!("the mic server answered a device switch with {other:?}")),
    }
}

/// Why [`read_ready`] refused a greeting. Two kinds, because a reconnect tries again after
/// the first and stops on the second.
enum Refused {
    /// No `ready` this client reads: nothing in time, a closed connection, or a frame that
    /// is not a `ready` it parses.
    Unread(String),
    /// A `ready` declaring a protocol this client does not speak.
    Version(String),
}

impl From<Refused> for String {
    fn from(r: Refused) -> String {
        match r {
            Refused::Unread(e) | Refused::Version(e) => e,
        }
    }
}

/// Adopt the server's declaration. A field the server leaves out keeps the module's own
/// value, filled in by [`crate::protocol::Ready`].
///
/// A greeting this client cannot read, and a protocol version it does not speak, are
/// refused before attaching: on its own framing the client would decode segments by
/// numbers the server never declared, from a server whose version it never checked, and a
/// mismatched build would read as a quiet room. `0` is accepted: it is a server from
/// before the field, which speaks what version 1 documents.
async fn read_ready(wrx: &mut WsRx, framing: &Framing) -> Result<(), Refused> {
    let unread = |what: String| {
        Refused::Unread(format!("the mic server's greeting could not be read: {what}"))
    };
    let t = match tokio::time::timeout(Duration::from_secs(10), wrx.next()).await {
        Ok(Some(Ok(Message::Text(t)))) => t,
        Ok(Some(Ok(_))) => return Err(unread("the first frame was not text".into())),
        Ok(Some(Err(e))) => return Err(unread(format!("the connection failed: {e}"))),
        Ok(None) => return Err(unread("the server closed the connection".into())),
        Err(_) => return Err(unread("nothing arrived within 10s".into())),
    };
    let parsed = serde_json::from_str::<serde_json::Value>(&t).ok();
    let Some(ServerFrame::Ready(ready)) = parsed.as_ref().and_then(ServerFrame::parse) else {
        let shown: String = t.chars().take(200).collect();
        return Err(unread(format!("{shown} is not a ready frame this client reads")));
    };
    if ready.protocol != 0 && ready.protocol != PROTOCOL {
        return Err(Refused::Version(format!(
            "the mic server speaks protocol {} and this client speaks {PROTOCOL} — \
             the two were built from different checkouts",
            ready.protocol,
        )));
    }
    // Segments are decoded as mono int16 whatever is declared, so a mismatch is logged.
    if !ready.is_mono_i16() {
        warn!("the mic server declares {}ch/{}-byte samples, but this client decodes \
               mono int16 — segments will be wrong", ready.channels, ready.sample_width);
    }
    info!("[Audio] attached to a server speaking protocol {}, {}Hz, {} samples/frame",
          ready.protocol, ready.sample_rate, ready.frame_samples);
    framing.set(ready.framing());
    Ok(())
}

// ───────────────────────────── the connection task ─────────────────────────────

/// Owns the socket for the life of the subscription: forwards events, answers requests,
/// and reconnects when the server goes away.
async fn run(
    cfg: AudioClientConfig,
    device: Option<String>,
    framing: Framing,
    mut wtx: WsTx,
    mut wrx: WsRx,
    events: mpsc::Sender<VadEvent>,
    mut cmds: mpsc::Receiver<Cmd>,
) {
    loop {
        let ended = serve(&mut wtx, &mut wrx, &events, &mut cmds).await;
        match ended {
            End::HandleGone => {
                // Unsubscribe so the server detaches now, not when the socket times out:
                // the microphone may be waiting on it to close.
                let _ = send_frame(&mut wtx, &ClientFrame::Unsubscribe).await;
                let _ = wtx.send(Message::Close(None)).await;
                return;
            }
            End::Disconnected => {
                if subscription_dropped(&events, &cmds) {
                    return;
                }
                warn!("[Audio] the mic server went away — reconnecting");
                match reconnect(&cfg, device.as_deref(), &framing, &events, &cmds).await {
                    Some((tx2, rx2)) => {
                        wtx = tx2;
                        wrx = rx2;
                        info!("[Audio] reattached to the microphone");
                    }
                    // The subscription was dropped, or what came back up speaks a protocol
                    // this client does not.
                    None => return,
                }
            }
        }
    }
}

/// What the next binary frame is, from the header before it.
#[derive(Clone, Copy)]
enum Header {
    /// An utterance, or a piece of one: an event.
    Segment(usize),
    /// The answer to `so_far`.
    Partial(usize),
}

enum End {
    /// The socket died. Reconnect.
    Disconnected,
    /// Every handle was dropped. Detach and stop.
    HandleGone,
}

/// One connection's lifetime.
async fn serve(
    wtx: &mut WsTx,
    wrx: &mut WsRx,
    events: &mpsc::Sender<VadEvent>,
    cmds: &mut mpsc::Receiver<Cmd>,
) -> End {
    // The header a binary frame belongs to. Taken when that frame arrives, so a header
    // is consumed by exactly one segment or answer.
    let mut pending: Option<Header> = None;
    // Requests waiting for an answer, in the order they were sent. The server answers in
    // order on one socket, so the front of this queue is whose answer just arrived.
    let mut waiting: std::collections::VecDeque<Reply> = Default::default();

    loop {
        tokio::select! {
            incoming = wrx.next() => {
                let Some(Ok(msg)) = incoming else { return End::Disconnected };
                match msg {
                    Message::Text(t) => {
                        let Ok(v) = serde_json::from_str::<serde_json::Value>(&t) else {
                            warn!("unparseable frame from the mic server: {}", t);
                            continue;
                        };
                        match ServerFrame::parse(&v) {
                            Some(ServerFrame::SpeechStart) => {
                                if events.send(VadEvent::SpeechStart).await.is_err() {
                                    return End::HandleGone;
                                }
                            }
                            Some(ServerFrame::Segment { samples }) => {
                                pending = Some(Header::Segment(samples));
                            }
                            Some(ServerFrame::Partial { samples }) => {
                                pending = Some(Header::Partial(samples));
                            }
                            Some(ServerFrame::Error { message }) => {
                                match waiting.pop_front() {
                                    Some(r) => r.fail(message),
                                    None => warn!("[Audio] {}", message),
                                }
                            }
                            // Only the two frames a caller asks for are answers.
                            Some(answer @ (ServerFrame::Devices { .. } | ServerFrame::Device { .. })) => {
                                match waiting.pop_front() {
                                    Some(Reply::Frame(r)) => { let _ = r.send(Ok(answer)); }
                                    Some(r) => r.fail(format!(
                                        "the mic server answered so_far with {answer:?}")),
                                    None => {}
                                }
                            }
                            other => debug!("[Audio] ignoring frame {:?}", other),
                        }
                    }
                    Message::Binary(bytes) => {
                        let Some(header) = pending.take() else {
                            warn!("[Audio] audio arrived without a header — dropped");
                            continue;
                        };
                        let samples = decode_i16_le(&bytes);
                        let (Header::Segment(expected) | Header::Partial(expected)) = header;
                        if samples.len() != expected {
                            warn!("[Audio] header said {} samples, frame carried {}",
                                  expected, samples.len());
                        }
                        match header {
                            Header::Segment(_) => {
                                if events.send(VadEvent::SpeechEnd { samples }).await.is_err() {
                                    return End::HandleGone;
                                }
                            }
                            // Every segment before it is already on `events`: each was sent
                            // there before the next frame was read.
                            Header::Partial(_) => match waiting.pop_front() {
                                Some(Reply::Audio(r)) => { let _ = r.send(Ok(samples)); }
                                Some(r) => r.fail(
                                    "the mic server answered a request with audio".into()),
                                None => debug!("[Audio] a partial nobody asked for — dropped"),
                            },
                        }
                    }
                    Message::Close(_) => return End::Disconnected,
                    _ => {}
                }
            }
            cmd = cmds.recv() => {
                let Some(Cmd { frame, reply }) = cmd else { return End::HandleGone };
                match send_frame(wtx, &frame).await {
                    Ok(()) => waiting.push_back(reply),
                    Err(e) => {
                        reply.fail(e);
                        return End::Disconnected;
                    }
                }
            }
        }
    }
}

/// Whether the subscription is over: the handle sends the commands and the receiver takes
/// the events, and [`serve`] ends on either being dropped. A reconnect after that would
/// start a server and open the microphone for nobody.
fn subscription_dropped(events: &mpsc::Sender<VadEvent>, cmds: &mpsc::Receiver<Cmd>) -> bool {
    events.is_closed() || cmds.is_closed()
}

/// Reconnect and re-subscribe, retrying until the server answers `subscribed`, the
/// subscription is dropped, or the server that answers speaks a protocol this client does
/// not. That last case stops: asking again will not change the version, and the caller's
/// receiver closing tells it the subscription is over. A greeting this client cannot read,
/// which a server mid-restart can leave by closing before it greets, and a `subscribe`
/// refused or not answered within [`REQUEST_TIMEOUT`], are failed attempts like a server
/// not there.
///
/// The wait before each attempt doubles from [`RECONNECT_DELAY`], and is this call's own,
/// so every reconnect starts again at the first wait.
async fn reconnect(
    cfg: &AudioClientConfig,
    device: Option<&str>,
    framing: &Framing,
    events: &mpsc::Sender<VadEvent>,
    cmds: &mpsc::Receiver<Cmd>,
) -> Option<(WsTx, WsRx)> {
    let mut wait = RECONNECT_DELAY;
    loop {
        tokio::time::sleep(wait).await;
        wait = next_wait(wait, cfg.start_timeout);
        if subscription_dropped(events, cmds) {
            return None;
        }
        match connect(cfg).await {
            Ok((mut wtx, mut wrx)) => {
                match read_ready(&mut wrx, framing).await {
                    Ok(()) => {}
                    Err(Refused::Unread(e)) => {
                        warn!("[Audio] {} — trying again", e);
                        continue;
                    }
                    Err(Refused::Version(e)) => {
                        warn!("[Audio] {} — not reattaching", e);
                        return None;
                    }
                }
                // Starting a server can take its whole start timeout, long enough for the
                // handle to go.
                if subscription_dropped(events, cmds) {
                    return None;
                }
                match attach(&mut wtx, &mut wrx, device).await {
                    Ok(()) => return Some((wtx, wrx)),
                    Err(e) => warn!("[Audio] could not re-subscribe: {} — trying again", e),
                }
            }
            Err(e) => debug!("[Audio] still no mic server: {}", e),
        }
    }
}

/// The wait before the next attempt, after one that waited `last` failed: twice as long,
/// held at `cap`, and never shorter than [`RECONNECT_DELAY`] however short `cap` is.
fn next_wait(last: Duration, cap: Duration) -> Duration {
    last.saturating_mul(2).min(cap.max(RECONNECT_DELAY))
}

async fn connect(cfg: &AudioClientConfig) -> Result<(WsTx, WsRx), String> {
    if !server_core::is_listening(&cfg.addr).await {
        server_core::ensure_started(&SERVER_ID, cfg.bootstrap()).await?;
    }
    let (ws, _) = connect_async(&cfg.url)
        .await
        .map_err(|e| format!("cannot reach the mic server at {}: {e}", cfg.url))?;
    Ok(ws.split())
}

/// Send `subscribe` for `device` and wait for the server's `subscribed`, the one way the
/// first attach and every reconnect attach. A refusal, no answer within
/// [`REQUEST_TIMEOUT`] or a socket that ends first is the `Err`, returned after a Close
/// frame to the server.
async fn attach(wtx: &mut WsTx, wrx: &mut WsRx, device: Option<&str>) -> Result<(), String> {
    let subscribe = ClientFrame::Subscribe { device: device.map(str::to_string) };
    let answered = match send_frame(wtx, &subscribe).await {
        Ok(()) => read_answer(wrx, |f| matches!(f, ServerFrame::Subscribed { .. })).await,
        Err(e) => Err(e),
    };
    match answered {
        Ok(_) => Ok(()),
        Err(e) => {
            let _ = wtx.send(Message::Close(None)).await;
            Err(e)
        }
    }
}

async fn send_frame(wtx: &mut WsTx, frame: &ClientFrame) -> Result<(), String> {
    wtx.send(Message::Text(frame.to_value().to_string().into()))
        .await
        .map_err(|e| format!("cannot send to the mic server: {e}"))
}

/// int16 little-endian, the wire format of a segment. An odd trailing byte is dropped:
/// half a sample is not a sample.
fn decode_i16_le(bytes: &[u8]) -> Vec<i16> {
    bytes
        .chunks_exact(2)
        .map(|c| i16::from_le_bytes([c[0], c[1]]))
        .collect()
}

// ───────────────────────────── one-shot queries ─────────────────────────────

/// Ask the server what devices exist, without subscribing. This path never sends
/// `subscribe`, so a settings panel listing microphones does not open one.
pub async fn query_devices(
    cfg: &AudioClientConfig,
) -> Result<(Vec<(String, bool)>, Option<String>), String> {
    device_list(one_shot(cfg, ClientFrame::ListDevices).await?)
}

/// Choose the device the server opens, without subscribing.
pub async fn choose_device(
    cfg: &AudioClientConfig,
    device: Option<&str>,
) -> Result<Option<String>, String> {
    chosen_device(
        one_shot(cfg, ClientFrame::SetDevice { device: device.map(str::to_string) }).await?,
    )
}

async fn one_shot(cfg: &AudioClientConfig, frame: ClientFrame) -> Result<ServerFrame, String> {
    let (mut wtx, mut wrx) = connect(cfg).await?;
    // Read past `ready`, refusing a greeting this client cannot read or a protocol it does
    // not speak, as `subscribe` does.
    let framing = Framing(Arc::new(StdMutex::new(AudioConfig::default())));
    read_ready(&mut wrx, &framing).await?;
    send_frame(&mut wtx, &frame).await?;
    let answer = read_answer(&mut wrx, |f| {
        matches!(f, ServerFrame::Devices { .. } | ServerFrame::Device { .. })
    })
    .await?;
    let _ = wtx.send(Message::Close(None)).await;
    Ok(answer)
}

/// Read frames until the server answers the request just sent, within
/// [`REQUEST_TIMEOUT`]: an `error` is a refusal, a frame `answers` picks is the answer, and
/// any other frame is skipped.
async fn read_answer(
    wrx: &mut WsRx,
    answers: fn(&ServerFrame) -> bool,
) -> Result<ServerFrame, String> {
    let deadline = tokio::time::Instant::now() + REQUEST_TIMEOUT;
    loop {
        let msg = tokio::time::timeout_at(deadline, wrx.next())
            .await
            .map_err(|_| "the mic server did not answer".to_string())?;
        let Some(Ok(Message::Text(t))) = msg else {
            return Err("the mic server closed the connection".into());
        };
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&t) else { continue };
        match ServerFrame::parse(&v) {
            Some(ServerFrame::Error { message }) => return Err(message),
            Some(frame) if answers(&frame) => return Ok(frame),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::time::Instant;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::Mutex as TokioMutex;

    use crate::protocol::InputDevice;

    // ── an in-process `mic_server`, scripted ─────────────────────────────
    //
    // It sends `ready` and then what the script says, with no microphone behind it, and
    // records every frame a client sent. Its frames come from `crate::protocol`, as the
    // real server's do, so it cannot agree with the client while both disagree with the
    // server.

    struct Fake {
        url: String,
        addr: String,
        seen: Arc<TokioMutex<Vec<serde_json::Value>>>,
        /// Every connection accepted, the bare probe `connect` opens first included.
        connections: Arc<AtomicUsize>,
        /// Every WebSocket connection the fake sent a greeting on.
        greeted: Arc<AtomicUsize>,
        /// When each `subscribe` arrived, across connections.
        subscribes: Arc<TokioMutex<Vec<Instant>>>,
    }

    fn text(v: serde_json::Value) -> Message {
        Message::Text(v.to_string().into())
    }

    /// Unlike the defaults, so a client reporting 16000/512 is reading its own values
    /// instead of the server's `ready`.
    fn distinctive_framing() -> AudioConfig {
        AudioConfig {
            sample_rate: 48000,
            mic_chunk_samples: 1024,
            min_audio_samples: 4800,
            preroll_frames: 10,
            vad_silence_ms: 2300,
            vad_min_speech_ms: 500,
            vad_speech_threshold: 0.7,
        }
    }

    fn standard_ready() -> serde_json::Value {
        ServerFrame::ready(&distinctive_framing()).to_value()
    }

    /// What the fake does once it has sent `ready`.
    #[derive(Clone, Copy, PartialEq)]
    enum Script {
        /// Answer requests only.
        Requests,
        /// Answer `subscribe` with an onset and one segment.
        OneUtterance,
        /// Answer `subscribe`, then close the connection, as a server that went away.
        Hangup,
        /// Answer the first `subscribe` and hang up, refuse the second as a server that
        /// cannot open the microphone, and answer the third with one utterance.
        HangupThenRefuse,
        /// Refuse every `subscribe`, as a server that cannot open the microphone.
        Refuse,
        /// Answer the first `subscribe` and hang up, greet the second connection with a
        /// `ready` this client cannot read, and answer the next `subscribe` with one
        /// utterance.
        HangupThenUnreadable,
        /// Answer `so_far` with a segment that ended first and then the `partial`: the
        /// segment as [`SEGMENT`], the partial as [`SO_FAR`].
        SoFar,
    }

    /// The utterance `Script::SoFar` sends ahead of its answer.
    const SEGMENT: [i16; 4] = [0, 16384, -16384, 1];
    /// The utterance in progress `Script::SoFar` answers with.
    const SO_FAR: [i16; 3] = [7, -7, 300];

    /// A header and the binary frame it announces.
    async fn send_audio<S>(tx: &mut S, header: ServerFrame, pcm: &[i16])
    where
        S: SinkExt<Message> + Unpin,
    {
        let _ = tx.send(text(header.to_value())).await;
        let bytes: Vec<u8> = pcm.iter().flat_map(|s| s.to_le_bytes()).collect();
        let _ = tx.send(Message::Binary(bytes.into())).await;
    }

    /// `standard_ready` with its `sample_rate` as text, which the audio `Ready` has no
    /// tolerant reader for.
    fn unreadable_ready() -> serde_json::Value {
        let mut ready = standard_ready();
        ready["sample_rate"] = json!("48000");
        ready
    }

    async fn fake_server(ready: serde_json::Value, script: Script) -> Fake {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = Arc::new(TokioMutex::new(Vec::new()));
        let recorded = seen.clone();
        let connections = Arc::new(AtomicUsize::new(0));
        let accepted = connections.clone();
        let subscribes = Arc::new(TokioMutex::new(Vec::new()));
        let arrivals = subscribes.clone();
        let greeted = Arc::new(AtomicUsize::new(0));
        let greetings = greeted.clone();

        tokio::spawn(async move {
            loop {
                // Accept in a loop: `connect` first opens a bare TCP connection to probe,
                // which would otherwise take the only accept.
                let Ok((stream, _)) = listener.accept().await else { return };
                accepted.fetch_add(1, Ordering::SeqCst);
                let Ok(ws) = tokio_tungstenite::accept_async(stream).await else { continue };
                let (mut tx, mut rx) = ws.split();
                let nth_greeting = greetings.fetch_add(1, Ordering::SeqCst) + 1;
                let greeting = if script == Script::HangupThenUnreadable && nth_greeting == 2 {
                    unreadable_ready()
                } else {
                    ready.clone()
                };
                if tx.send(text(greeting)).await.is_err() {
                    continue;
                }
                while let Some(Ok(msg)) = rx.next().await {
                    let Message::Text(t) = msg else { continue };
                    let Ok(v) = serde_json::from_str::<serde_json::Value>(&t) else { continue };
                    let kind = v.get("type").and_then(|x| x.as_str()).unwrap_or("").to_string();
                    let wanted = v.get("device").cloned().unwrap_or(serde_json::Value::Null);
                    recorded.lock().await.push(v);
                    let named = wanted.as_str().map(str::to_string);
                    if kind == "so_far" && script == Script::SoFar {
                        send_audio(&mut tx, ServerFrame::Segment { samples: SEGMENT.len() }, &SEGMENT)
                            .await;
                        send_audio(&mut tx, ServerFrame::Partial { samples: SO_FAR.len() }, &SO_FAR)
                            .await;
                        continue;
                    }
                    let mut nth = 0;
                    let reply = match kind.as_str() {
                        "subscribe" => {
                            let mut at = arrivals.lock().await;
                            at.push(Instant::now());
                            nth = at.len();
                            if script == Script::Refuse
                                || (script == Script::HangupThenRefuse && nth == 2)
                            {
                                ServerFrame::Error {
                                    message: "cannot open the microphone: no input device".into(),
                                }
                            } else {
                                ServerFrame::Subscribed { device: named, subscribers: 1 }
                            }
                        }
                        "list_devices" => ServerFrame::Devices {
                            devices: vec![
                                InputDevice { name: "Headset".into(), is_default: false },
                                InputDevice { name: "Microphone Array".into(), is_default: true },
                            ],
                            current: Some("Headset".into()),
                        },
                        // The server answers with what it actually switched to, which is
                        // what the client reports back to its caller.
                        "set_device" => ServerFrame::Device { device: named },
                        _ => continue,
                    };
                    if tx.send(text(reply.to_value())).await.is_err() {
                        break;
                    }
                    let refused_once = script == Script::HangupThenRefuse;
                    let unreadable_once = script == Script::HangupThenUnreadable;
                    let utter = script == Script::OneUtterance
                        || (refused_once && nth == 3)
                        || (unreadable_once && nth == 2);
                    let hang_up = script == Script::Hangup
                        || ((refused_once || unreadable_once) && nth == 1);
                    if kind == "subscribe" && utter {
                        let _ = tx.send(text(ServerFrame::SpeechStart.to_value())).await;
                        send_audio(&mut tx, ServerFrame::Segment { samples: SEGMENT.len() }, &SEGMENT)
                            .await;
                    }
                    if kind == "subscribe" && hang_up {
                        let _ = tx.send(Message::Close(None)).await;
                        break;
                    }
                }
            }
        });

        Fake {
            url: server_core::ws_url(&addr.to_string()),
            addr: addr.to_string(),
            seen,
            connections,
            greeted,
            subscribes,
        }
    }

    fn cfg_for(f: &Fake) -> AudioClientConfig {
        AudioClientConfig { url: f.url.clone(), addr: f.addr.clone(), ..Default::default() }
    }

    /// The framing comes from `ready`, not from the client's own defaults.
    #[tokio::test]
    async fn subscribing_adopts_the_servers_declared_framing() {
        let f = fake_server(standard_ready(), Script::Requests).await;
        let (sub, _events) = AudioSubscription::subscribe(&cfg_for(&f), None).await.unwrap();
        assert_eq!(sub.framing().get(), distinctive_framing());
    }

    /// A `ready` with no fields leaves the module's own values, not a zero to divide by.
    /// Built by hand, because the enum cannot produce the frame of a server too old to
    /// have the fields.
    #[tokio::test]
    async fn a_server_that_declares_nothing_leaves_the_modules_values() {
        let f = fake_server(json!({"type": "ready"}), Script::Requests).await;
        let (sub, _events) = AudioSubscription::subscribe(&cfg_for(&f), None).await.unwrap();
        assert_eq!(sub.framing().get(), AudioConfig::default());
    }

    /// A protocol version this client does not speak is refused before attaching, and the
    /// error names both numbers.
    #[tokio::test]
    async fn a_ready_declaring_a_protocol_this_client_does_not_speak_is_refused() {
        let mut ahead = crate::protocol::Ready::declare(&distinctive_framing());
        ahead.protocol = 2;
        let f = fake_server(ServerFrame::Ready(ahead).to_value(), Script::Requests).await;

        let e = AudioSubscription::subscribe(&cfg_for(&f), None)
            .await
            .err()
            .expect("a protocol this client cannot read is not an attachment");
        assert!(e.contains('2'), "the error must name what the server speaks: {e}");
        assert!(e.contains(&PROTOCOL.to_string()), "and what this client speaks: {e}");

        // The path that never subscribes refuses too, so a settings panel does not list
        // devices off a server it cannot decode.
        let e = query_devices(&cfg_for(&f)).await.err().expect("refused there too");
        assert!(e.contains('2'), "{e}");
    }

    /// A greeting this client cannot read is refused before attaching, as a version it does
    /// not speak is, on the path that subscribes and on the one that never does.
    #[tokio::test]
    async fn a_greeting_this_client_cannot_read_is_refused() {
        let f = fake_server(unreadable_ready(), Script::Requests).await;

        let e = AudioSubscription::subscribe(&cfg_for(&f), None)
            .await
            .err()
            .expect("a greeting this client cannot read is not an attachment");
        assert!(e.contains("greeting could not be read"), "{e}");
        let e = query_devices(&cfg_for(&f)).await.err().expect("refused there too");
        assert!(e.contains("greeting could not be read"), "{e}");
        let seen = f.seen.lock().await;
        assert!(seen.is_empty(), "nothing is sent past an unread greeting: {seen:?}");
    }

    /// A greeting this client cannot read on a reconnect is a failed attempt, not the end
    /// of the subscription: the task drops that connection, tries again after the doubled
    /// wait, and the next utterance arrives on the same receiver.
    #[tokio::test]
    async fn an_unreadable_greeting_on_a_reconnect_is_tried_again() {
        let f = fake_server(standard_ready(), Script::HangupThenUnreadable).await;
        let (_sub, mut events) = AudioSubscription::subscribe(&cfg_for(&f), None).await.unwrap();
        // The two waits, `RECONNECT_DELAY` and its double, and room for a slow machine.
        let within = RECONNECT_DELAY * 3 + Duration::from_secs(5);
        let onset = tokio::time::timeout(within, events.recv())
            .await
            .expect("nothing arrived after the unreadable greeting");
        assert_eq!(onset, Some(VadEvent::SpeechStart));
        assert_eq!(
            events.recv().await,
            Some(VadEvent::SpeechEnd { samples: vec![0, 16384, -16384, 1] }),
        );
        assert_eq!(
            f.greeted.load(Ordering::SeqCst),
            3,
            "the first connection, the unread greeting and the one after it",
        );
        assert_eq!(f.subscribes.lock().await.len(), 2, "one subscribe each on the first and third");
    }

    /// The device a subscriber wants goes on the wire with `subscribe`, so the server
    /// can honour it while the microphone is still closed.
    #[tokio::test]
    async fn the_wanted_device_is_stated_when_attaching() {
        let f = fake_server(standard_ready(), Script::Requests).await;
        let (_sub, _events) =
            AudioSubscription::subscribe(&cfg_for(&f), Some("Headset")).await.unwrap();
        let seen = f.seen.lock().await;
        assert_eq!(seen[0]["type"], "subscribe");
        assert_eq!(seen[0]["device"], "Headset");
    }

    /// Onset, then the utterance decoded back into the samples the server sent.
    #[tokio::test]
    async fn an_utterance_arrives_as_speech_start_then_a_decoded_segment() {
        let f = fake_server(standard_ready(), Script::OneUtterance).await;
        let (_sub, mut events) = AudioSubscription::subscribe(&cfg_for(&f), None).await.unwrap();
        assert_eq!(events.recv().await, Some(VadEvent::SpeechStart));
        assert_eq!(
            events.recv().await,
            Some(VadEvent::SpeechEnd { samples: vec![0, 16384, -16384, 1] }),
        );
    }

    /// `so_far` comes back through the request path with the partial's samples, and the
    /// segment the server sent before the answer is already waiting on the events
    /// receiver, never on the answer.
    #[tokio::test]
    async fn so_far_returns_the_partial_after_the_segments_sent_before_it() {
        let f = fake_server(standard_ready(), Script::SoFar).await;
        let (sub, mut events) = AudioSubscription::subscribe(&cfg_for(&f), None).await.unwrap();

        assert_eq!(sub.ask_so_far().await.unwrap(), SO_FAR.to_vec());
        assert_eq!(events.try_recv().ok(), Some(VadEvent::SpeechEnd { samples: SEGMENT.to_vec() }),
                   "the segment is on the receiver when the answer returns");
        assert_eq!(f.seen.lock().await.last().unwrap()["type"], "so_far");
    }

    /// A subscription dropped while its server is away starts no server and sends no
    /// `subscribe`: nothing connects to the address once the handle and its receiver are
    /// gone.
    #[tokio::test]
    async fn a_dropped_subscription_stops_reconnecting() {
        let f = fake_server(standard_ready(), Script::Hangup).await;
        let (sub, events) = AudioSubscription::subscribe(&cfg_for(&f), None).await.unwrap();
        // Long enough for the task to read the hangup and wait to reconnect.
        tokio::time::sleep(Duration::from_millis(300)).await;
        let before = f.connections.load(Ordering::SeqCst);
        drop(sub);
        drop(events);
        tokio::time::sleep(RECONNECT_DELAY + Duration::from_secs(1)).await;
        assert_eq!(f.connections.load(Ordering::SeqCst), before,
                   "a dropped subscription connected again");
    }

    /// A `subscribe` refused on a reconnect is a failed attempt: the task tries again after
    /// the doubled wait, and the next utterance arrives on the same receiver.
    #[tokio::test]
    async fn a_resubscribe_refused_on_a_reconnect_is_tried_again() {
        let f = fake_server(standard_ready(), Script::HangupThenRefuse).await;
        let (_sub, mut events) = AudioSubscription::subscribe(&cfg_for(&f), None).await.unwrap();
        // The two waits, `RECONNECT_DELAY` and its double, and room for a slow machine.
        let within = RECONNECT_DELAY * 3 + Duration::from_secs(5);
        let onset = tokio::time::timeout(within, events.recv())
            .await
            .expect("nothing arrived after the refused re-subscribe");
        assert_eq!(onset, Some(VadEvent::SpeechStart));
        assert_eq!(
            events.recv().await,
            Some(VadEvent::SpeechEnd { samples: vec![0, 16384, -16384, 1] }),
        );

        let at = f.subscribes.lock().await;
        assert_eq!(at.len(), 3, "the first subscribe, the refused one and the retry");
        let retry = at[2].duration_since(at[1]);
        assert!(retry >= RECONNECT_DELAY * 2, "the retry came {retry:?} after the refusal");
    }

    /// A `subscribe` refused on the first attach is the `Err` of `subscribe`, carrying the
    /// server's message, and not a handle that never hears anything.
    #[tokio::test]
    async fn a_subscribe_refused_on_the_first_attach_is_an_error() {
        let f = fake_server(standard_ready(), Script::Refuse).await;
        let e = AudioSubscription::subscribe(&cfg_for(&f), None)
            .await
            .err()
            .expect("a refused subscribe is not an attachment");
        assert!(e.contains("cannot open the microphone"),
                "the error must carry the server's message: {e}");
    }

    /// The panel's two questions, answered over the same socket the events arrive on.
    #[tokio::test]
    async fn the_panel_can_list_and_switch_devices_through_a_subscription() {
        let f = fake_server(standard_ready(), Script::Requests).await;
        let (sub, _events) = AudioSubscription::subscribe(&cfg_for(&f), None).await.unwrap();

        let (devices, current) = sub.list_devices().await.unwrap();
        assert_eq!(devices.len(), 2);
        assert_eq!(devices[1], ("Microphone Array".into(), true));
        assert_eq!(current.as_deref(), Some("Headset"));

        assert_eq!(sub.set_device(Some("Microphone Array")).await.unwrap().as_deref(),
                   Some("Microphone Array"));
    }

    /// Listing microphones opens none: the one-shot path never subscribes.
    #[tokio::test]
    async fn a_device_query_never_subscribes() {
        let f = fake_server(standard_ready(), Script::Requests).await;
        let (devices, current) = query_devices(&cfg_for(&f)).await.unwrap();
        assert_eq!(devices[0].0, "Headset");
        assert_eq!(current.as_deref(), Some("Headset"));
        let seen = f.seen.lock().await;
        assert!(seen.iter().all(|v| v["type"] != "subscribe"),
                "a device query must never attach to the microphone: {seen:?}");
    }

    /// int16 little-endian, and a truncated frame does not panic.
    #[test]
    fn segments_decode_as_int16_little_endian() {
        assert_eq!(decode_i16_le(&[0x00, 0x00, 0x00, 0x40, 0x00, 0xc0, 0x01, 0x00]),
                   vec![0, 16384, -16384, 1]);
        assert_eq!(decode_i16_le(&[0x01]), Vec::<i16>::new());
        assert_eq!(decode_i16_le(&[]), Vec::<i16>::new());
    }

    /// Under the default start timeout the waits run 2, 4, 8, 16 and 30 s and stay at 30;
    /// a start timeout shorter than the first wait leaves every wait at the first.
    #[test]
    fn the_reconnect_wait_doubles_up_to_the_start_timeout() {
        let cap = AudioClientConfig::default().start_timeout;
        let mut waits = vec![RECONNECT_DELAY];
        for _ in 0..5 {
            waits.push(next_wait(*waits.last().unwrap(), cap));
        }
        assert_eq!(waits, [2, 4, 8, 16, 30, 30].map(Duration::from_secs));

        let short = Duration::from_millis(500);
        let mut wait = RECONNECT_DELAY;
        for _ in 0..3 {
            wait = next_wait(wait, short);
            assert_eq!(wait, RECONNECT_DELAY);
        }
    }

    /// With no binary named, nothing is spawned and the error says what to start.
    #[tokio::test]
    async fn auto_start_disabled_names_what_to_start_and_spawns_nothing() {
        let cfg = AudioClientConfig {
            url: "ws://127.0.0.1:1/ws".into(),
            addr: "127.0.0.1:1".into(),
            exe: None,
            ..Default::default()
        };
        let t = Instant::now();
        let e = AudioSubscription::subscribe(&cfg, None).await.err().expect("nothing listens at :1");
        assert!(e.contains("auto-start is disabled"), "{e}");
        assert!(e.contains("mic_server"), "the error must name the binary: {e}");
        assert!(t.elapsed() < Duration::from_secs(2), "it waited: {:?}", t.elapsed());
    }

    /// A named binary that is not there is reported by its path.
    #[tokio::test]
    async fn a_missing_binary_is_reported_by_path() {
        let cfg = AudioClientConfig {
            url: "ws://127.0.0.1:1/ws".into(),
            addr: "127.0.0.1:1".into(),
            exe: Some(PathBuf::from("definitely/not/a/binary")),
            ..Default::default()
        };
        let e = AudioSubscription::subscribe(&cfg, None).await.err().expect("nothing listens");
        assert!(e.contains("definitely"), "{e}");
        assert!(e.contains("cargo build"), "{e}");
    }

    /// The state directory is this module's own, derived from its identity.
    #[test]
    fn the_state_dir_is_this_modules_own() {
        assert!(AudioClientConfig::default().state_dir.ends_with("mic_core"));
        assert!(AudioClientConfig::default().state_dir.is_absolute());
    }

    /// The default address is this module's own port, 41772; `config::SERVER_ID` says
    /// why. Two modules on one port fail like a protocol bug.
    #[test]
    fn the_default_address_is_this_modules_own_port() {
        let d = AudioClientConfig::default();
        assert!(d.addr.ends_with(":41772"), "{}", d.addr);
        assert_eq!(d.url, server_core::ws_url(&d.addr));
        assert!(d.exe.is_none(), "auto-start is opt-in: the caller names the binary");
        // A subscriber dials what the server binds: both come from one identity.
        assert_eq!(d.addr, SERVER_ID.addr());
    }
}
