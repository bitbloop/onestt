//! `SttClient`: a connection to the process that owns the model.
//!
//! A process that only wants the words sends PCM to `stt_server` and reads text back,
//! instead of holding a second interpreter and model, over a gigabyte for a `medium.en`
//! worker that has transcribed (docs/history.md, section The shipped model, measured on an
//! accented speaker (2026-11-11)). One server also sets the model, the language and the
//! capture rate in one place.
//!
//! Starting a server when nothing listens is `server_core`'s, and this module is the STT
//! side of the socket. The bring-up rules (the probe, the start under `start.lock`, the
//! wait) are in server_core/README.md, section The two rules this crate exists to hold.

use std::path::PathBuf;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use tokio::net::TcpStream;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async, tungstenite::Message};
use tracing::warn;

use server_core::timing::Hop;

use crate::config::{SERVER_ID, SttConfig};
use crate::pipeline::encode_i16_le;
use crate::protocol::{ClientFrame, PROTOCOL, ServerFrame};

type Ws = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// How long a client waits for one transcription, so a server that stopped answering is
/// an error and not a turn that never ends; a turn is the id a client mints for its
/// requests, which the server writes into its log and onto its reply. 120 s covers a cold
/// model load behind the socket, which the first request pays when the server's startup
/// warmup failed.
const REPLY_TIMEOUT: Duration = Duration::from_secs(120);

/// How to reach the server, and how to start one if it is not there.
#[derive(Debug, Clone)]
pub struct SttClientConfig {
    /// e.g. `ws://127.0.0.1:8771/ws`.
    pub url: String,
    /// `host:port` for the probe that asks whether anything is listening.
    pub addr: String,
    /// The `stt_server` binary. `None` disables auto-start, and a missing server is then
    /// an error naming what to start.
    pub exe: Option<PathBuf>,
    /// Working directory for the spawned server. The server finds its module and
    /// `stt_server.toml` from its own executable and the config [`Self::envs`] names,
    /// never from this directory.
    pub workdir: PathBuf,
    /// Environment handed to the spawned server, so it resolves the same interpreter
    /// and listens where this client looks.
    pub envs: Vec<(String, String)>,
    /// How long a just-started server has to accept connections: process start, not the
    /// model load, since the server binds before it warms.
    pub start_timeout: Duration,
    /// Where `start.lock` and the spawned server's log live.
    pub state_dir: PathBuf,
}

impl Default for SttClientConfig {
    fn default() -> Self {
        Self {
            // From the module's identity: the client dials what the server binds.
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

impl SttClientConfig {
    /// The fields `server_core`'s bring-up reads: where to probe, what to spawn and where
    /// to put the lock.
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

/// A connection to the STT server. It owns a socket, never a model.
///
/// The rate and the language are the server's, read from its `ready` frame; a server too
/// old to declare them leaves [`SttConfig`]'s values in place.
pub struct SttClient {
    ws: Ws,
    /// The rate the server asks clients to capture at.
    pub sample_rate: u32,
    /// The language the model is being asked for.
    pub language: String,
    /// The protocol version the server greeted with. `0` is a server too old to declare
    /// one. Any other version but [`PROTOCOL`] is refused at [`SttClient::connect`].
    pub protocol: u32,
    /// The turn id every request carries until it is changed; `None` sends none. Per
    /// turn and not per call, because a caller keeps one turn across several calls.
    turn: Option<String>,
    /// What the last transcription cost: the time the server had it, and the rest. Only
    /// the server can tell a slow model from the queue behind the one worker. `None`
    /// before the first transcription, or from a server too old to stamp its replies.
    pub last_hop: Option<Hop>,
}

impl SttClient {
    /// Connect, starting the server first if nothing is listening.
    pub async fn connect(cfg: &SttClientConfig) -> Result<Self, String> {
        if !server_core::is_listening(&cfg.addr).await {
            server_core::ensure_started(&SERVER_ID, cfg.bootstrap()).await?;
        }
        let (ws, _) = connect_async(&cfg.url)
            .await
            .map_err(|e| format!("cannot reach the STT server at {}: {e}", cfg.url))?;
        let d = SttConfig::default();
        let mut me = Self {
            ws,
            sample_rate: d.sample_rate,
            language: d.language,
            protocol: 0,
            turn: None,
            last_hop: None,
        };
        me.read_ready().await?;
        Ok(me)
    }

    /// Read the server's `ready` greeting and take its numbers; one it omits falls back
    /// through a serde default on the frame ([`crate::protocol`]).
    ///
    /// **A greeting this client cannot read, and a version it does not speak, are refused
    /// here**, before any request. On its own defaults the client would send at a rate the
    /// server never declared, to a server whose version it never checked; on a mismatched
    /// build it would half-read frames and report a quiet room. `0` is a server built
    /// before the field existed, which speaks version 1.
    async fn read_ready(&mut self) -> Result<(), String> {
        let unread = |what: String| format!("the STT server's greeting could not be read: {what}");
        let t = match tokio::time::timeout(Duration::from_secs(10), self.ws.next()).await {
            Ok(Some(Ok(Message::Text(t)))) => t,
            Ok(Some(Ok(_))) => return Err(unread("the first frame was not text".into())),
            Ok(Some(Err(e))) => return Err(unread(format!("the connection failed: {e}"))),
            Ok(None) => return Err(unread("the server closed the connection".into())),
            Err(_) => return Err(unread("nothing arrived within 10s".into())),
        };
        let parsed = serde_json::from_str::<serde_json::Value>(&t).ok();
        let Some(ServerFrame::Ready { sample_rate, language, protocol }) =
            parsed.as_ref().and_then(ServerFrame::parse)
        else {
            let shown: String = t.chars().take(200).collect();
            return Err(unread(format!("{shown} is not a ready frame this client reads")));
        };
        if protocol != 0 && protocol != PROTOCOL {
            return Err(format!(
                "the STT server speaks protocol {protocol} and this client speaks \
                 {PROTOCOL} — the two were built from different checkouts"
            ));
        }
        self.sample_rate = sample_rate;
        self.language = language;
        self.protocol = protocol;
        Ok(())
    }

    /// Transcribe one complete utterance: int16 mono samples at `sample_rate`.
    ///
    /// **An empty string is a valid answer, not an error**: a quiet room transcribes to
    /// nothing. `Err` means the server could not transcribe at all, or the connection is
    /// gone.
    ///
    /// `sample_rate` is per request and not [`Self::sample_rate`]: the caller records at
    /// whatever its device gives, and the server resamples from the rate it is told.
    pub async fn transcribe(
        &mut self,
        samples: &[i16],
        sample_rate: u32,
    ) -> Result<String, String> {
        let header = ClientFrame::Transcribe {
            sample_rate: Some(sample_rate),
            turn: self.turn.clone(),
        }
        .to_value();
        let sent_at = server_core::now_ms();
        self.last_hop = None;
        self.send(&header).await?;
        self.ws
            .send(Message::Binary(encode_i16_le(samples).into()))
            .await
            .map_err(|e| format!("cannot send audio to the STT server: {e}"))?;

        loop {
            let msg = match tokio::time::timeout(REPLY_TIMEOUT, self.ws.next()).await {
                Ok(Some(Ok(m))) => m,
                Ok(Some(Err(e))) => return Err(format!("STT server connection failed: {e}")),
                // A server gone mid-request, which a caller handles apart from a refusal.
                Ok(None) => return Err("the STT server closed the connection".into()),
                Err(_) => {
                    return Err(format!(
                        "the STT server did not answer within {}s",
                        REPLY_TIMEOUT.as_secs()
                    ));
                }
            };
            let Message::Text(t) = msg else { continue };
            let Ok(v) = serde_json::from_str::<serde_json::Value>(&t) else {
                warn!("unparseable frame from the STT server: {}", t);
                continue;
            };
            // The stamps are `server_core::timing` fields beside the payload, not part of
            // this protocol, so the hop is read off the raw frame.
            match ServerFrame::parse(&v) {
                Some(ServerFrame::Text { text }) => {
                    self.last_hop = Hop::from_reply(&v, sent_at);
                    return Ok(text);
                }
                Some(ServerFrame::Error { message }) => {
                    self.last_hop = Hop::from_reply(&v, sent_at);
                    return Err(message);
                }
                _ => {}
            }
        }
    }

    /// Set the turn every request carries from here on, or `None` to send none. A
    /// correlation handle: the server writes it into its log and back onto the reply, so
    /// the logs of several processes read as one turn.
    pub fn set_turn(&mut self, turn: Option<String>) {
        self.turn = turn;
    }

    /// End the session. The server keeps its worker loaded for the next client.
    pub async fn stop(&mut self) -> Result<(), String> {
        self.send(&ClientFrame::Stop.to_value()).await
    }

    async fn send(&mut self, v: &serde_json::Value) -> Result<(), String> {
        self.ws
            .send(Message::Text(v.to_string().into()))
            .await
            .map_err(|e| format!("cannot send to the STT server: {e}"))
    }
}

/// Where the server is, and the environment to start it with: the config file and
/// address this process resolved, so a server started from here listens where this
/// client looks. The interpreter is passed only when this process has one.
///
/// `exe` is the `stt_server` beside the running executable, the one built from the same
/// tree. `None` (not built) disables auto-start, and [`SttClient::connect`] then names
/// the missing binary.
#[cfg(feature = "host")]
pub fn client_config(cfg: &crate::host::ServerConfig, paths: &crate::host::Paths) -> SttClientConfig {
    let addr = server_core::addr(&cfg.host, cfg.port);
    let mut envs = SERVER_ID.start_envs(&cfg.host, cfg.port);
    // An empty `STT_SERVER__PYTHON_EXE` would blank the value in the server's own
    // `stt_server.toml`, and the server would refuse to start.
    if !cfg.python_exe.trim().is_empty() {
        envs.push((format!("{}PYTHON_EXE", SERVER_ID.env_prefix()), cfg.python_exe.clone()));
    }
    let exe = std::env::current_exe().ok().and_then(|p| {
        let candidate = p.with_file_name(SERVER_ID.binary_file());
        candidate.is_file().then_some(candidate)
    });
    SttClientConfig {
        url: server_core::ws_url(&addr),
        addr,
        exe,
        workdir: paths.module_dir.clone(),
        envs,
        ..Default::default()
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use serde_json::json;
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex as StdMutex};
    use std::time::Instant;

    // ── an in-process `stt_server`, scripted ───────────────────────────────
    //
    // One `text` per transcription, no model, every frame recorded. Its frames come from
    // `crate::protocol`, so the fake cannot agree with the client while both disagree
    // with the server. `listen`'s tests transcribe through it too.

    pub(crate) struct Fake {
        url: String,
        addr: String,
        seen: Arc<StdMutex<Vec<serde_json::Value>>>,
        audio: Arc<StdMutex<Vec<Vec<u8>>>>,
    }

    fn text_frame(v: serde_json::Value) -> Message {
        Message::Text(v.to_string().into())
    }

    /// Not the defaults, so a client reporting 16000 and "en" has not read the server's
    /// `ready`.
    pub(crate) fn standard_ready() -> serde_json::Value {
        ServerFrame::ready(48000, "de".into()).to_value()
    }

    /// `reply` turns the audio frame into whatever the server would answer with.
    pub(crate) async fn fake_server_with(
        ready: serde_json::Value,
        reply: fn(&[u8]) -> serde_json::Value,
    ) -> Fake {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = Arc::new(StdMutex::new(Vec::new()));
        let audio = Arc::new(StdMutex::new(Vec::new()));
        let (rec_json, rec_audio) = (seen.clone(), audio.clone());

        tokio::spawn(async move {
            // A loop: `connect`'s listening probe is a bare TCP connection and takes the
            // first accept.
            loop {
                let Ok((stream, _)) = listener.accept().await else { return };
                let Ok(ws) = tokio_tungstenite::accept_async(stream).await else { continue };
                let (mut tx, mut rx) = ws.split();
                if tx.send(text_frame(ready.clone())).await.is_err() {
                    continue;
                }
                while let Some(Ok(msg)) = rx.next().await {
                    match msg {
                        Message::Text(t) => {
                            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&t) {
                                rec_json.lock().unwrap().push(v);
                            }
                        }
                        Message::Binary(b) => {
                            rec_audio.lock().unwrap().push(b.to_vec());
                            if tx.send(text_frame(reply(&b))).await.is_err() {
                                break;
                            }
                        }
                        _ => {}
                    }
                }
            }
        });

        Fake {
            url: server_core::ws_url(&addr.to_string()),
            addr: addr.to_string(),
            seen,
            audio,
        }
    }

    pub(crate) fn heard(pcm: &[u8]) -> serde_json::Value {
        ServerFrame::Text { text: format!("heard {} samples", pcm.len() / 2) }.to_value()
    }

    /// `connect`'s error, or a panic naming what answered. `unwrap_err` would need
    /// `SttClient` to be `Debug`.
    async fn connect_err(cfg: &SttClientConfig) -> String {
        match SttClient::connect(cfg).await {
            Err(e) => e,
            Ok(_) => panic!("something answered at {}", cfg.addr),
        }
    }

    pub(crate) fn cfg_for(f: &Fake) -> SttClientConfig {
        SttClientConfig { url: f.url.clone(), addr: f.addr.clone(), ..Default::default() }
    }

    /// The rate and the language come off `ready`; a consumer keeps no copy of them.
    #[tokio::test]
    async fn connecting_adopts_the_servers_declared_numbers() {
        let f = fake_server_with(standard_ready(), heard).await;
        let c = SttClient::connect(&cfg_for(&f)).await.unwrap();
        assert_eq!(c.sample_rate, 48000);
        assert_eq!(c.language, "de");
        assert_eq!(c.protocol, PROTOCOL, "and the version those numbers belong to");
    }

    /// A server that declares nothing leaves the module's own values in place, not a zero
    /// a client would record at. Built by hand, because the enum cannot produce that frame.
    #[tokio::test]
    async fn a_server_that_declares_nothing_leaves_the_modules_values() {
        let f = fake_server_with(json!({"type": "ready"}), heard).await;
        let c = SttClient::connect(&cfg_for(&f)).await.unwrap();
        assert_eq!(c.sample_rate, SttConfig::default().sample_rate);
        assert_eq!(c.language, SttConfig::default().language);
        assert_eq!(c.protocol, 0, "an undeclared version is 0, not a refusal");
    }

    /// A version this client does not speak is refused at connect, naming both numbers.
    #[tokio::test]
    async fn a_ready_declaring_a_protocol_this_client_does_not_speak_is_refused() {
        let ahead = ServerFrame::Ready { sample_rate: 48000, language: "de".into(), protocol: 2 };
        let f = fake_server_with(ahead.to_value(), heard).await;
        let e = connect_err(&cfg_for(&f)).await;
        assert!(e.contains('2'), "the error must name what the server speaks: {e}");
        assert!(
            e.contains(&PROTOCOL.to_string()),
            "and what this client speaks: {e}",
        );
    }

    /// A greeting this client cannot read is refused at connect, as a version it does not
    /// speak is: on its own defaults it would talk to a server whose version it never read.
    /// One frame that is not a `ready`, one `ready` whose `sample_rate` is text.
    #[tokio::test]
    async fn a_greeting_this_client_cannot_read_is_refused() {
        for greeting in [
            ServerFrame::Text { text: "hello".into() }.to_value(),
            json!({"type": "ready", "sample_rate": "48000", "language": "de", "protocol": PROTOCOL}),
        ] {
            let f = fake_server_with(greeting.clone(), heard).await;
            let e = connect_err(&cfg_for(&f)).await;
            assert!(e.contains("greeting could not be read"), "{greeting}: {e}");
            assert!(f.seen.lock().unwrap().is_empty(), "{greeting}: a request was sent");
        }
    }

    /// The request is a header stating the rate, then the audio as int16 LE. The rate on
    /// the wire is the one the caller passed, not the one `ready` declared.
    #[tokio::test]
    async fn a_transcription_sends_a_header_then_the_audio_and_returns_the_text() {
        let f = fake_server_with(standard_ready(), heard).await;
        let mut c = SttClient::connect(&cfg_for(&f)).await.unwrap();
        let text = c.transcribe(&[0, 16384, -16384, 1], 16000).await.unwrap();
        assert_eq!(text, "heard 4 samples");

        let seen = f.seen.lock().unwrap().clone();
        assert_eq!(seen.len(), 1, "one header per transcription: {seen:?}");
        assert_eq!(seen[0]["type"], "transcribe");
        assert_eq!(seen[0]["sample_rate"], 16000, "the caller's rate, not the declared one");
        assert_eq!(
            f.audio.lock().unwrap()[0],
            vec![0x00, 0x00, 0x00, 0x40, 0x00, 0xc0, 0x01, 0x00],
            "int16 little-endian, in order",
        );
    }

    /// The turn rides on the header and the server's stamps come back on the reply, and
    /// neither gets into the transcript.
    #[tokio::test]
    async fn a_turn_reaches_the_server_and_its_stamps_come_back() {
        let f = fake_server_with(standard_ready(), |pcm| {
            let mut v = heard(pcm);
            // As the real server does: stamps beside the payload, not in it.
            server_core::timing::stamp_reply(&mut v, Some("t-5-2"), server_core::now_ms());
            v
        }).await;
        let mut c = SttClient::connect(&cfg_for(&f)).await.unwrap();
        c.set_turn(Some("t-5-2".into()));

        let text = c.transcribe(&[0, 1, 2, 3], 16000).await.unwrap();
        assert_eq!(text, "heard 4 samples", "the stamps are not in the transcript");

        let seen = f.seen.lock().unwrap().clone();
        assert_eq!(seen[0]["turn"], "t-5-2", "the header carries the turn");
        assert_eq!(seen[0]["sample_rate"], 16000, "and the request's own fields survive");

        let hop = c.last_hop.expect("a stamped reply yields a hop");
        assert!(hop.round_trip_ms >= hop.server_ms.saturating_sub(1),
                "{hop:?}");
    }

    /// A client that states no turn still works, and a server too old to stamp leaves the
    /// hop `None`.
    #[tokio::test]
    async fn no_turn_and_no_stamps_is_a_working_transcription_with_no_hop() {
        let f = fake_server_with(standard_ready(), heard).await;
        let mut c = SttClient::connect(&cfg_for(&f)).await.unwrap();
        assert_eq!(c.transcribe(&[0; 4], 16000).await.unwrap(), "heard 4 samples");
        assert!(c.last_hop.is_none(), "an unstamped reply must not produce a made-up hop");
        assert!(f.seen.lock().unwrap()[0].get("turn").is_none(), "none stated, none sent");
    }

    /// Silence is an answer, not an error.
    #[tokio::test]
    async fn an_empty_transcript_is_ok_not_an_error() {
        let f = fake_server_with(standard_ready(), |_| {
            ServerFrame::Text { text: String::new() }.to_value()
        })
        .await;
        let mut c = SttClient::connect(&cfg_for(&f)).await.unwrap();
        assert_eq!(c.transcribe(&[1, 2, 3], 16000).await.unwrap(), "");
    }

    /// The server says it cannot transcribe at all. It must reach the caller, or a broken
    /// model looks like silence.
    #[tokio::test]
    async fn an_unavailable_server_reaches_the_caller_as_an_error() {
        let f = fake_server_with(standard_ready(), |_| {
            ServerFrame::Error { message: "STT unavailable — see the server's log".into() }
                .to_value()
        })
        .await;
        let mut c = SttClient::connect(&cfg_for(&f)).await.unwrap();
        let e = c.transcribe(&[1, 2, 3], 16000).await.unwrap_err();
        assert!(e.contains("STT unavailable"), "{e}");
    }

    /// Two transcriptions on one connection, answered in order: the socket lasts the
    /// caller's session.
    #[tokio::test]
    async fn one_connection_serves_utterance_after_utterance() {
        let f = fake_server_with(standard_ready(), heard).await;
        let mut c = SttClient::connect(&cfg_for(&f)).await.unwrap();
        assert_eq!(c.transcribe(&[0; 2], 16000).await.unwrap(), "heard 2 samples");
        assert_eq!(c.transcribe(&[0; 5], 16000).await.unwrap(), "heard 5 samples");
        assert!(c.stop().await.is_ok());
    }

    /// With no binary named, nothing is spawned and the error says what to start. A
    /// client that guessed could start a server from inside a test run.
    #[tokio::test]
    async fn auto_start_disabled_names_what_to_start_and_spawns_nothing() {
        let cfg = SttClientConfig {
            url: "ws://127.0.0.1:1/ws".into(),
            addr: "127.0.0.1:1".into(),
            exe: None,
            ..Default::default()
        };
        let t = Instant::now();
        let e = connect_err(&cfg).await;
        assert!(e.contains("auto-start is disabled"), "{e}");
        assert!(e.contains("stt_server"), "the error must name the binary: {e}");
        assert!(t.elapsed() < Duration::from_secs(2), "it waited: {:?}", t.elapsed());
    }

    /// A named binary that is not there is reported by its path, which is what the user
    /// has to fix.
    #[tokio::test]
    async fn a_missing_binary_is_reported_by_path() {
        let cfg = SttClientConfig {
            url: "ws://127.0.0.1:1/ws".into(),
            addr: "127.0.0.1:1".into(),
            exe: Some(PathBuf::from("definitely/not/a/binary")),
            ..Default::default()
        };
        let e = connect_err(&cfg).await;
        assert!(e.contains("definitely"), "{e}");
        assert!(e.contains("cargo build"), "{e}");
    }

    /// What the server binds and what a client dials is one address, derived from
    /// [`SERVER_ID`] on both sides. Needs `client` and `host` in one build, as `mcp` has.
    #[test]
    #[cfg(feature = "host")]
    fn the_client_default_dials_the_servers_default() {
        let server = crate::host::ServerConfig::default();
        let client = SttClientConfig::default();
        // Spelled out and not built with `ws_url`, so the derivation is not checked
        // against itself.
        assert_eq!(client.addr, format!("{}:{}", server.host, server.port));
        assert_eq!(client.url, format!("ws://{}:{}/ws", server.host, server.port));
    }

    /// The state dir is this module's own, derived from its identity. The rule is
    /// `server_core`'s and is tested there.
    #[test]
    fn the_state_dir_is_this_modules_own() {
        assert!(SttClientConfig::default().state_dir.ends_with("stt_core"));
        assert!(SttClientConfig::default().state_dir.is_absolute());
    }

    // ── `client_config` ─────────────────────────────────────────────────────

    #[cfg(feature = "host")]
    fn host_cfg_for(module: &str, host: &str, port: u16) -> crate::host::ServerConfig {
        crate::host::ServerConfig {
            module_dir: module.into(),
            host: host.into(),
            port,
            python_exe: r"C:\python\python.exe".into(),
            ..crate::host::ServerConfig::default()
        }
    }

    /// A client aims at the server its own config describes, and hands a server it starts
    /// the same description; a mismatch is a server that started and nobody could reach.
    #[test]
    #[cfg(feature = "host")]
    fn the_client_aims_where_the_config_says_and_hands_that_on() {
        // Absolute on every platform: on Linux `C:\m\stt` is a relative name.
        let module = std::env::temp_dir().join("m").join("stt");
        let cfg = host_cfg_for(&module.to_string_lossy(), "127.0.0.1", 8781);
        let c = client_config(&cfg, &crate::host::Paths::resolve(&cfg));
        assert_eq!(c.addr, "127.0.0.1:8781");
        assert_eq!(c.url, "ws://127.0.0.1:8781/ws");
        assert_eq!(c.workdir, module);

        let get = |k: &str| c.envs.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
        assert_eq!(get("STT_SERVER__PORT"), Some("8781".into()),
                   "a spawned server must listen where this client looks");
        assert_eq!(get("STT_SERVER__HOST"), Some("127.0.0.1".into()));
        assert_eq!(get("STT_SERVER__PYTHON_EXE"), Some(r"C:\python\python.exe".into()),
                   "a bare `python` in a launcher's PATH is not the shell's");
        assert_eq!(get("STT_SERVER_CONFIG"), Some(crate::host::config_path()),
                   "the server reads the same file this process read");
    }

    /// An interpreter the calling process was not given is not forwarded as an empty one,
    /// which would blank the value in the server's `stt_server.toml`.
    #[test]
    #[cfg(feature = "host")]
    fn an_unset_interpreter_is_not_forwarded_at_all() {
        let cfg = crate::host::ServerConfig {
            python_exe: String::new(),
            ..host_cfg_for(r"C:\m\stt", "127.0.0.1", 8771)
        };
        let c = client_config(&cfg, &crate::host::Paths::resolve(&cfg));
        assert!(!c.envs.iter().any(|(n, _)| n == "STT_SERVER__PYTHON_EXE"),
                "an empty value is not a value: {:?}", c.envs);
        assert!(c.envs.iter().any(|(n, _)| n == "STT_SERVER_CONFIG"),
                "the config file still travels: {:?}", c.envs);

        let blank = crate::host::ServerConfig {
            python_exe: "   ".into(),
            ..host_cfg_for(r"C:\m\stt", "127.0.0.1", 8771)
        };
        let c = client_config(&blank, &crate::host::Paths::resolve(&blank));
        assert!(!c.envs.iter().any(|(n, _)| n == "STT_SERVER__PYTHON_EXE"),
                "whitespace is not a value either: {:?}", c.envs);
    }

    /// `client_config` states nothing about what STT runs: the model, quantization and
    /// language are the module's (`SttConfig`, `stt_server.toml`).
    #[test]
    #[cfg(feature = "host")]
    fn the_client_recipe_states_no_model_values() {
        let cfg = host_cfg_for(r"C:\m\stt", "127.0.0.1", 8771);
        let c = client_config(&cfg, &crate::host::Paths::resolve(&cfg));
        let names: Vec<&str> = c.envs.iter().map(|(k, _)| k.as_str()).collect();
        for leaked in ["STT_SERVER__STT__MODEL", "STT_SERVER__STT__COMPUTE_TYPE",
                       "STT_SERVER__STT__LANGUAGE", "STT_SERVER__STT__SAMPLE_RATE"] {
            assert!(!names.contains(&leaked), "{leaked} belongs to the module: {names:?}");
        }
    }
}
