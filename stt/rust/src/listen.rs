//! A bounded window on the room, and what was said into it.
//!
//! `stt_mcp`'s `listen` tool and `onestt listen` both call [`listen_window`]. Nothing here
//! holds a device or a model: a window attaches to `mic_server`, keeps the utterances
//! that land inside it, detaches, and asks `stt_server` what they said.
//!
//! ## `listen` records the room
//!
//! A window makes the calling process a reason for the machine's microphone to be open,
//! and it hears whatever is in the room. These are its bounds, stated here once:
//!
//! - **The module bounds the window, not the caller.** 10 s when the caller names none,
//!   clamped to at least 1 s and at most [`LISTEN_MAX_SECONDS`], 30 s: a caller asking for
//!   an hour gets 30 s. A sentence still underway when the window ends gets the server's
//!   end-of-utterance silence plus 1 s, and no more. One still going after that is cut at
//!   that moment: the mic server is asked for it as it stands (`so_far`), its words up to
//!   the close come back as the last line, and no audio after the close is transcribed.
//!   The answer ends on a note that speech was still underway (`underway`), never that
//!   nobody spoke; a mic server that predates `so_far` gives the note without those
//!   words. Speech from before the window is not
//!   returned: an utterance already underway when it opened, because another subscriber
//!   held the device, keeps the declared pre-roll (the audio from before the VAD's onset,
//!   sent in front of an utterance) before the opening and what follows.
//!   There is no "listen until I say stop": another window is another call, as visible
//!   as the first.
//! - **It cannot open a device.** The `listen` feature takes `audio_core` with
//!   `default-features = false`, so cpal is compiled into nothing that links this, and
//!   `no_binary_here_can_link_a_microphone` holds the flag. `mic_server` opens the
//!   microphone for its first subscriber and closes it when the last one leaves.
//! - **Nothing is written to disk and no audio comes back.** The PCM is in memory for the
//!   length of the window, goes to `stt_server`, and only the words are returned.
//! - **`mic_server` logs the attach and the detach**, with the caller's peer address
//!   and how long it held its subscription.
//! - **One microphone means one audio stream.** A window receives the same utterances as
//!   any other subscriber and does not take the device away from it.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use audio_core::client::{AudioClientConfig, AudioSubscription};
use audio_core::event::VadEvent;
use tracing::{info, warn};

use crate::cli::{Fault, Heard};
use crate::client::{SttClient, SttClientConfig};

/// The ceiling on a window, in seconds, and the privacy bound: long enough to answer a
/// question, short enough that a mistake is over in half a minute. A larger request is
/// clamped, not refused, so the caller still gets a transcript of a predictable window.
pub const LISTEN_MAX_SECONDS: f64 = 30.0;

/// The window when the caller names none. Long enough for one answer.
const LISTEN_DEFAULT_SECONDS: f64 = 10.0;

/// The floor: the pre-roll alone is about 800 ms, so a shorter window could only report
/// that nothing was said.
const LISTEN_MIN_SECONDS: f64 = 1.0;

/// Extra time, on top of the server's end-of-utterance silence, that a window waits for a
/// sentence already underway when it ends. Without it, speech from 1 s to 4 s in a 5 s
/// window is still inside `vad_silence_ms` at 5 s, and the caller hears nothing was said.
const LISTEN_TAIL_SLACK: Duration = Duration::from_secs(1);

/// How long a window that closes on speech waits for the mic server's answer to `so_far`.
/// The server answers at its VAD loop's next frame, 32 ms at the shipped framing, plus two
/// hops on this machine; the bound is what a mic server that predates `so_far`, and
/// ignores it, costs a window.
const LISTEN_ANSWER_WAIT: Duration = Duration::from_millis(500);

/// Where the mic server is, and the environment to start it with. The address comes
/// from `mic_server.toml` and `MIC_SERVER__*`, the config `mic_server` itself reads,
/// so no client keeps its own copy of the port. `exe` is the caller's, since that file
/// cannot name a binary; [`server_core::server_exe`] finds one.
pub fn audio_client_config(
    cfg: &audio_core::host::ServerConfig,
    module_dir: PathBuf,
    exe: Option<PathBuf>,
) -> AudioClientConfig {
    let addr = server_core::addr(&cfg.host, cfg.port);
    AudioClientConfig {
        url: server_core::ws_url(&addr),
        addr,
        exe,
        workdir: module_dir,
        // No framing value is passed: the mic server declares the rate, the pre-roll
        // and the VAD thresholds in its `ready` frame.
        envs: audio_core::SERVER_ID.start_envs(&cfg.host, cfg.port),
        ..Default::default()
    }
}

/// The window the caller gets, which is not always the one it asked for. A function of
/// its own so the clamp is tested without a microphone. NaN gets the default.
pub fn window_seconds(requested: Option<f64>) -> f64 {
    match requested {
        Some(s) if s.is_finite() => s.clamp(LISTEN_MIN_SECONDS, LISTEN_MAX_SECONDS),
        _ => LISTEN_DEFAULT_SECONDS,
    }
}

/// The part of a segment (an utterance, or a piece of a long one, as `mic_server` sends
/// it) that arrived `arrived` after the window opened which is not older than the opening
/// less `preroll` samples. A segment carries no capture time, so its last sample is taken
/// as captured on arrival: the delivery latency is kept, never cut.
fn windows_share(mut samples: Vec<i16>, rate: u32, arrived: Duration, preroll: usize) -> Vec<i16> {
    let inside = (arrived.as_secs_f64() * f64::from(rate)) as usize;
    let cut = samples.len().saturating_sub(inside.saturating_add(preroll));
    samples.drain(..cut);
    samples
}

/// What a window's transcriptions add up to, and which outcome is an error.
///
/// 1. **Something was said.** One line per utterance: two things said in one window are
///    two things, and joining them would invent a sentence nobody said.
/// 2. **Speech was recorded and nothing came back.** An answer: somebody made a sound
///    this could not make out.
/// 3. **Every segment failed to transcribe.** STT broke, and that is an error. Reported
///    as (2), it would say the room was mumbling when the server had gone away.
///
/// A pure function, so the three are tested without a microphone.
pub fn window_answer(
    window: f64,
    segments: usize,
    said: &[String],
    failure: Option<String>,
) -> Result<String, String> {
    if !said.is_empty() {
        return Ok(said.join("\n"));
    }
    if let Some(e) = failure {
        return Err(format!(
            "the {window:.0}s window recorded {segments} segment(s) of speech but none \
             could be transcribed: {e}"
        ));
    }
    Ok(format!(
        "({segments} segment(s) of speech in the {window:.0}s window, none of it intelligible)"
    ))
}

/// What a window keeps of audio that arrived `arrived` after it opened, at the framing it
/// was captured at: its share of the window, or nothing under the floor. `what` names it
/// in the log.
fn kept(
    samples: Vec<i16>,
    f: &audio_core::AudioConfig,
    arrived: Duration,
    what: &str,
) -> Option<(Vec<i16>, u32)> {
    let whole = samples.len();
    let preroll = f.preroll_frames.saturating_mul(f.mic_chunk_samples as usize);
    let samples = windows_share(samples, f.sample_rate, arrived, preroll);
    if samples.len() < whole {
        info!("[listen] {what} began before the window — {} of {} samples kept",
              samples.len(), whole);
    }
    // The consumer enforces this floor: docs/history.md, section Gotchas.
    if (samples.len() as u32) < f.min_audio_samples {
        info!("[listen] {what} of {} samples is below the floor — dropped", samples.len());
        return None;
    }
    info!("[listen] {what} {:.2}s at +{:.1}s",
          samples.len() as f64 / f64::from(f.sample_rate.max(1)),
          arrived.as_secs_f64());
    Some((samples, f.sample_rate))
}

/// The line a window ends on when somebody was still speaking at its ceiling, so it is
/// never read as a quiet room. `cut_heard`: the line before it is that sentence's words
/// up to the close.
fn underway_note(window: f64, cut_heard: bool) -> String {
    if cut_heard {
        format!("(speech was still underway when the {window:.0}s window closed: the line \
                 above is what was said until then)")
    } else {
        format!("(speech was still underway when the {window:.0}s window closed)")
    }
}

/// One window: attach to the microphone `mic_server` owns, keep the utterances that
/// land inside the window, detach, and transcribe them.
///
/// The two servers are arguments, so this owns nothing past the call. The subscription
/// is dropped before `stt_server` is contacted, so the device is not held open through
/// seconds of transcription.
///
/// The `Err` carries the codes [`crate::transcribe::transcribe_file`] uses: reaching
/// either server, a mic server refusing the `subscribe` because it cannot open a
/// microphone included, is [`Fault::no_server`], everything after that is
/// [`Fault::failed`].
pub async fn listen_window(
    server: &SttClientConfig,
    audio: &AudioClientConfig,
    requested: Option<f64>,
) -> Result<Heard, Fault> {
    let window = window_seconds(requested);
    // Set only when the clamp moved the request. NaN and an unstated window are not
    // requests.
    let asked = requested.filter(|r| r.is_finite() && *r != window);
    if requested.is_some_and(|r| r.is_finite() && r > LISTEN_MAX_SECONDS) {
        // Logged, because the answer is about a shorter window than the caller asked for.
        info!("[listen] {:.0}s requested — capped at {:.0}s", requested.unwrap_or(0.0), window);
    }

    let (sub, mut events) =
        AudioSubscription::subscribe(audio, None).await.map_err(Fault::no_server)?;
    // The mic server declares the framing on connect; this caller keeps no copy.
    let framing = sub.framing().get();
    info!("[listen] {:.0}s window @ {}Hz (segments end after {}ms of silence)",
          window, framing.sample_rate, framing.vad_silence_ms);

    let started = Instant::now();
    let window_end = started + Duration::from_secs_f64(window);
    // The absolute ceiling. A window cannot outlive this even if speech never stops.
    let hard_end = window_end
        + Duration::from_millis(u64::from(framing.vad_silence_ms))
        + LISTEN_TAIL_SLACK;

    // Each segment keeps the rate it was captured at: `mic_server` can restart under a
    // subscription and declare another framing.
    let mut segments: Vec<(Vec<i16>, u32)> = Vec::new();
    let mut speaking = false;
    let mut connected = true;
    loop {
        let now = Instant::now();
        let wait = if now < window_end {
            window_end - now
        } else if speaking && now < hard_end {
            // Somebody was mid-sentence when the clock ran out. See LISTEN_TAIL_SLACK.
            hard_end - now
        } else {
            break;
        };
        match tokio::time::timeout(wait, events.recv()).await {
            // The window or the grace expired; the loop head decides which.
            Err(_) => continue,
            // The server went away and did not come back. What was collected is still an
            // answer.
            Ok(None) => {
                warn!("[listen] the audio connection ended before the window did");
                connected = false;
                break;
            }
            Ok(Some(VadEvent::SpeechStart)) => speaking = true,
            Ok(Some(VadEvent::SpeechEnd { samples })) => {
                speaking = false;
                // Read again: after a reconnect, the server that sent these samples is
                // not the one that declared the framing above.
                let f = sub.framing().get();
                segments.extend(kept(samples, &f, started.elapsed(), "segment"));
            }
        }
    }

    // An onset no segment closed: the sentence was still going at the ceiling, or when
    // the audio connection ended.
    let underway = speaking;
    // The last segment is the sentence cut at the close.
    let mut cut = false;
    if underway && connected {
        // The mic server holds that sentence until a silence ends it; its words up to now
        // are the answer to `so_far`.
        let answer = tokio::time::timeout(LISTEN_ANSWER_WAIT, sub.ask_so_far()).await;
        let arrived = started.elapsed();
        let f = sub.framing().get();
        // A segment that came first ended the sentence at the close, and it is whole; the
        // answer then holds nothing of it.
        let mut ended = false;
        while let Ok(ev) = events.try_recv() {
            if let VadEvent::SpeechEnd { samples } = ev {
                ended = true;
                segments.extend(kept(samples, &f, arrived, "segment"));
            }
        }
        match answer {
            _ if ended => info!("[listen] the sentence ended at the close — kept whole"),
            Ok(Ok(so_far)) => {
                let piece = kept(so_far, &f, arrived, "sentence cut at the close");
                cut = piece.is_some();
                segments.extend(piece);
            }
            Ok(Err(e)) => warn!("[listen] no words for the sentence cut at the close: {}", e),
            Err(_) => warn!("[listen] the mic server did not answer so_far within {}ms — \
                             no words for the sentence cut at the close",
                            LISTEN_ANSWER_WAIT.as_millis()),
        }
    }

    drop(sub);
    let listened = started.elapsed().as_secs_f64();
    if segments.is_empty() {
        // Before the STT server is contacted, so an empty window costs no model load.
        let text = if underway {
            info!("[listen] speech still underway after {:.1}s — detached", listened);
            underway_note(window, false)
        } else {
            info!("[listen] nothing said in {:.1}s — detached", listened);
            format!("(nobody said anything in the {window:.0}s window)")
        };
        return Ok(Heard {
            text,
            seconds: window,
            requested: asked,
            segments: 0,
            speech: false,
            underway,
            elapsed: listened,
        });
    }

    let mut stt = SttClient::connect(server).await.map_err(Fault::no_server)?;
    // One turn for the window, shared by its segments, so they read as one call in the
    // server's log: a turn is the id a client mints for its requests.
    stt.set_turn(Some(server_core::new_turn_id()));
    let mut said: Vec<String> = Vec::new();
    // The last failure, kept for [`window_answer`]: a window where every segment failed
    // is not a quiet window.
    let mut failure: Option<String> = None;
    // The cut sentence's words are the last line of `said`.
    let mut cut_heard = false;
    let last = segments.len() - 1;
    for (i, (samples, rate)) in segments.iter().enumerate() {
        // Each segment at its own capture rate, as `transcribe_file` does for a file.
        match stt.transcribe(samples, *rate).await {
            Ok(text) if !text.trim().is_empty() => {
                said.push(text.trim().to_string());
                cut_heard = cut && i == last;
            }
            Ok(_) => {}
            // One failed segment does not fail the window; the rest is still reported.
            Err(e) => {
                warn!("[listen] a segment failed to transcribe: {}", e);
                failure = Some(e);
            }
        }
    }
    let _ = stt.stop().await;

    info!("[listen] {} segment(s) in {:.1}s -> {} chars",
          segments.len(), listened, said.join(" ").len());
    let speech = !said.is_empty();
    window_answer(window, segments.len(), &said, failure)
        .map(|text| Heard {
            text: if underway {
                format!("{text}\n{}", underway_note(window, cut_heard))
            } else {
                text
            },
            seconds: window,
            requested: asked,
            segments: segments.len(),
            speech,
            underway,
            // The window plus the transcription after it; set beside `seconds`, it shows
            // what the model cost.
            elapsed: started.elapsed().as_secs_f64(),
        })
        // Every segment failed: STT was reached and broke, which is not a missing server.
        .map_err(Fault::failed)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A mic server that is not there and will not be started, so a window test fails
    /// on the connection at once without opening anything.
    fn no_audio() -> AudioClientConfig {
        AudioClientConfig {
            url: "ws://127.0.0.1:9/ws".into(),
            addr: "127.0.0.1:9".into(),
            exe: None,
            ..Default::default()
        }
    }

    /// The cap is the privacy bound, and the caller does not choose it.
    #[test]
    fn the_window_is_clamped_by_the_server_not_the_caller() {
        assert_eq!(window_seconds(Some(5.0)), 5.0, "a reasonable ask is honoured exactly");
        assert_eq!(window_seconds(Some(3600.0)), LISTEN_MAX_SECONDS, "an hour is not on offer");
        assert_eq!(window_seconds(Some(f64::INFINITY)), LISTEN_DEFAULT_SECONDS);
        assert_eq!(window_seconds(Some(0.0)), LISTEN_MIN_SECONDS,
                   "a zero-length window would report silence about a window nobody had");
        assert_eq!(window_seconds(Some(-30.0)), LISTEN_MIN_SECONDS);
        assert_eq!(window_seconds(None), LISTEN_DEFAULT_SECONDS);
        assert_eq!(window_seconds(Some(f64::NAN)), LISTEN_DEFAULT_SECONDS);
        const {
            assert!(LISTEN_MAX_SECONDS <= 60.0,
                    "the cap is what keeps a listening window from becoming a session")
        };
    }

    /// A monologue that began a minute before the window, under another subscriber, comes
    /// back as the window's share and the pre-roll, not as the minute.
    #[test]
    fn a_segment_that_began_before_the_window_keeps_only_the_windows_share() {
        // The shipped framing: 25 frames of 512 samples at 16 kHz.
        let preroll = 12_800;
        let at = Duration::from_secs;

        // 60 s of speech arriving 2 s into the window: 2 s and the pre-roll are kept, and
        // they are the newest samples.
        let segment = [vec![1i16; 960_000 - 44_800], vec![2i16; 44_800]].concat();
        let kept = windows_share(segment, 16_000, at(2), preroll);
        assert_eq!(kept.len(), 44_800, "only the end of the segment lies inside the window");
        assert!(kept.iter().all(|&s| s == 2), "the kept samples are the segment's last");

        // A segment that began inside the window, or inside the pre-roll before it, is
        // whole: this is every segment of a window that opened the device itself.
        let late = vec![3i16; 48_000];
        assert_eq!(windows_share(late.clone(), 16_000, at(5), preroll), late);
        let edge = vec![4i16; 44_800];
        assert_eq!(windows_share(edge.clone(), 16_000, at(2), preroll), edge);
        assert_eq!(windows_share(vec![4i16; 44_801], 16_000, at(2), preroll).len(), 44_800,
                   "one sample older than the pre-roll is outside the window");

        // At the opening only the pre-roll is inside; with none, nothing is.
        assert_eq!(windows_share(vec![5i16; 960_000], 16_000, at(0), preroll).len(), 12_800);
        assert!(windows_share(vec![5i16; 960_000], 16_000, at(0), 0).is_empty());

        // The share is time, read at the segment's own rate.
        assert_eq!(windows_share(vec![6i16; 960_000], 48_000, at(2), preroll).len(), 108_800);
    }

    /// The three outcomes of a window, and the one that is an error. A dead STT server
    /// reported as "none of it intelligible" would tell the caller the room was mumbling.
    #[test]
    fn a_window_that_could_not_be_transcribed_is_not_a_quiet_window() {
        let said = |s: &str| vec![s.to_string()];

        // Something was said: one line per utterance, never joined into a sentence.
        assert_eq!(window_answer(10.0, 1, &said("hello"), None).unwrap(), "hello");
        assert_eq!(
            window_answer(10.0, 2, &["one".into(), "two".into()], None).unwrap(),
            "one\ntwo",
            "two utterances are two things",
        );

        // Speech recorded, nothing came back: an answer, not a failure.
        let quiet = window_answer(10.0, 2, &[], None).unwrap();
        assert!(quiet.contains("none of it intelligible"), "{quiet}");

        // Every segment failed: STT broke, and the caller is told so.
        let broken =
            window_answer(10.0, 2, &[], Some("the STT server closed the connection".into()))
                .unwrap_err();
        assert!(broken.contains("none could be transcribed"), "{broken}");
        assert!(broken.contains("closed the connection"),
                "the reason has to survive to the caller: {broken}");

        // One failed segment among others: what was said wins.
        assert_eq!(
            window_answer(10.0, 2, &said("hello"), Some("one segment died".into())).unwrap(),
            "hello",
            "one bad segment must not throw away what the rest of the window said",
        );
    }

    /// **No binary built from this crate can open a microphone.** The manifest takes
    /// `audio_core` with `default-features = false`, and an edit that drops the flag fails
    /// here. The feature lines are read too: a feature taking `dep:audio_core` directly
    /// would be a second place the flag could differ.
    #[test]
    fn no_binary_here_can_link_a_microphone() {
        let manifest =
            std::fs::read_to_string(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml"))
                .expect("the crate manifest");
        let line_for = |key: &str| {
            manifest
                .lines()
                .find(|l| l.trim_start().starts_with(key))
                .unwrap_or_else(|| panic!("no `{key}` line in the manifest"))
                .to_string()
        };

        let dep = line_for("audio_core");
        assert!(dep.contains("default-features = false"),
                "cpal would be linked into every binary that listens: {dep}");
        assert!(!dep.contains("\"capture\""), "the capture half is mic_server's: {dep}");
        assert!(dep.contains("\"client\""), "a window subscribes: {dep}");

        // One route to the crate, and both binaries take it.
        let listen = line_for("listen =");
        assert!(listen.contains("dep:audio_core"),
                "the `listen` feature is what owns the dependency: {listen}");
        for binary in ["mcp =", "cli ="] {
            let feature = line_for(binary);
            assert!(feature.contains("\"listen\""),
                    "{binary} has to reach audio_core through `listen`: {feature}");
            assert!(!feature.contains("audio_core"),
                    "{binary} names the crate itself, which is a second place the flag can \
                     be set differently: {feature}");
        }
    }

    /// A window aims at the address the audio module's own config states, and hands a
    /// server it starts that same file, as the STT side does.
    #[test]
    fn listen_aims_where_mic_server_toml_says_and_hands_that_on() {
        let cfg = audio_core::host::ServerConfig {
            host: "127.0.0.1".into(),
            port: 41772,
            ..Default::default()
        };
        let c = audio_client_config(&cfg, PathBuf::from(r"C:\m\audio"), None);
        assert_eq!(c.addr, "127.0.0.1:41772");
        assert_eq!(c.url, "ws://127.0.0.1:41772/ws");
        assert_eq!(c.workdir, PathBuf::from(r"C:\m\audio"));

        let get = |k: &str| c.envs.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
        assert_eq!(get("MIC_SERVER__PORT"), Some("41772".into()));
        assert_eq!(get("MIC_SERVER__HOST"), Some("127.0.0.1".into()));
        assert_eq!(get("MIC_SERVER_CONFIG"), Some(audio_core::host::config_path()));

        // No framing value: the mic server declares those on connect.
        let names: Vec<&str> = c.envs.iter().map(|(k, _)| k.as_str()).collect();
        for leaked in ["MIC_SERVER__AUDIO__SAMPLE_RATE", "MIC_SERVER__AUDIO__PREROLL_FRAMES",
                       "MIC_SERVER__AUDIO__VAD_SILENCE_MS", "MIC_SERVER__DEVICE"] {
            assert!(!names.contains(&leaked), "{leaked} belongs to the audio module: {names:?}");
        }
    }

    /// An in-process `mic_server` with no microphone behind it: it greets with a 100 ms
    /// `vad_silence_ms`, answers `subscribe`, and then sends one onset or nothing, and
    /// never a segment. `so_far` is answered with that `partial`, or, with `None`, not at
    /// all, as a server that predates the request. Its frames are `audio_core::protocol`'s,
    /// as the real server's are.
    async fn mic_server_that_hears(onset: bool, so_far: Option<Vec<i16>>) -> AudioClientConfig {
        use audio_core::protocol::{ClientFrame, ServerFrame};
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let framing = audio_core::AudioConfig { vad_silence_ms: 100, ..Default::default() };
        let frame = |f: ServerFrame| Message::Text(f.to_value().to_string().into());
        tokio::spawn(async move {
            loop {
                // Accept in a loop: the client opens a bare TCP connection to probe first.
                let Ok((stream, _)) = listener.accept().await else { return };
                let Ok(ws) = tokio_tungstenite::accept_async(stream).await else { continue };
                let (mut tx, mut rx) = ws.split();
                if tx.send(frame(ServerFrame::ready(&framing))).await.is_err() {
                    continue;
                }
                while let Some(Ok(msg)) = rx.next().await {
                    let Message::Text(t) = msg else { continue };
                    match ClientFrame::parse_text(&t) {
                        Some(ClientFrame::Subscribe { .. }) => {
                            let attached = ServerFrame::Subscribed { device: None, subscribers: 1 };
                            let _ = tx.send(frame(attached)).await;
                            if onset {
                                let _ = tx.send(frame(ServerFrame::SpeechStart)).await;
                            }
                        }
                        Some(ClientFrame::SoFar) => {
                            let Some(pcm) = &so_far else { continue };
                            let _ = tx.send(frame(ServerFrame::Partial { samples: pcm.len() })).await;
                            let bytes: Vec<u8> = pcm.iter().flat_map(|s| s.to_le_bytes()).collect();
                            let _ = tx.send(Message::Binary(bytes.into())).await;
                        }
                        _ => {}
                    }
                }
            }
        });
        AudioClientConfig {
            url: server_core::ws_url(&addr),
            addr,
            exe: None,
            ..Default::default()
        }
    }

    /// A window that closes on a sentence with no end is not a quiet room (seen on a real
    /// microphone, 2026-12-03: talking past the end of a window answered "nobody said
    /// anything"). This mic server predates `so_far` and never answers it, so the call
    /// returns after the bounded wait, with the note and no words. The STT address has
    /// nothing behind it: a window with no segment contacts no STT server either way.
    #[tokio::test]
    async fn a_window_that_closes_on_speech_is_not_a_quiet_room() {
        let stt = SttClientConfig {
            url: "ws://127.0.0.1:9/ws".into(),
            addr: "127.0.0.1:9".into(),
            exe: None,
            ..Default::default()
        };

        let cut = listen_window(&stt, &mic_server_that_hears(true, None).await, Some(1.0))
            .await
            .expect("a window that heard an onset is an answer");
        assert!(cut.underway, "{cut:?}");
        assert_eq!(cut.segments, 0, "{cut:?}");
        assert!(!cut.speech, "no words came back: {cut:?}");
        assert!(!cut.text.contains("nobody said anything"), "{cut:?}");
        assert!(cut.text.contains("still underway"), "{cut:?}");
        // It waited out the grace for the sentence to end, 1 s, 100 ms and
        // LISTEN_TAIL_SLACK, then the bounded wait for the answer that never came.
        assert!(cut.elapsed >= 2.6, "{cut:?}");
        assert!(cut.elapsed < 5.0, "the wait for so_far is bounded: {cut:?}");
        assert_eq!(crate::cli::heard(&cut).json["underway"], serde_json::json!(true));

        let quiet = listen_window(&stt, &mic_server_that_hears(false, None).await, Some(1.0))
            .await
            .expect("a quiet window is an answer");
        assert!(!quiet.underway, "{quiet:?}");
        assert_eq!(quiet.text, "(nobody said anything in the 1s window)");
        assert_eq!(crate::cli::heard(&quiet).json["underway"], serde_json::json!(false));
    }

    /// A window cut mid-sentence returns that sentence's words up to the close: the mic
    /// server answers `so_far` with a second of speech, and the STT server, the in-process
    /// one `crate::client`'s tests build, says how many samples it heard.
    #[tokio::test]
    async fn a_window_cut_mid_sentence_returns_its_words_so_far() {
        use crate::client::tests::{cfg_for, fake_server_with, heard, standard_ready};
        let stt = fake_server_with(standard_ready(), heard).await;
        let mic = mic_server_that_hears(true, Some(vec![3i16; 16_000])).await;

        let cut = listen_window(&cfg_for(&stt), &mic, Some(1.0))
            .await
            .expect("a window cut mid-sentence is an answer");
        assert!(cut.underway, "{cut:?}");
        assert_eq!(cut.segments, 1, "the cut piece counts: {cut:?}");
        assert!(cut.speech, "{cut:?}");
        let lines: Vec<&str> = cut.text.lines().collect();
        assert_eq!(lines.len(), 2, "{cut:?}");
        assert_eq!(lines[0], "heard 16000 samples", "the whole piece reached the STT server");
        assert!(lines[1].contains("still underway") && lines[1].contains("line above"),
                "{cut:?}");
    }

    /// With no server and auto-start off, a window fails at once and names the binary to
    /// build. It does not wait out the window, and it cannot open a device itself.
    #[tokio::test]
    async fn a_window_with_no_mic_server_fails_at_once_and_names_it() {
        let server = SttClientConfig { exe: None, ..Default::default() };
        let t0 = Instant::now();
        let e = listen_window(&server, &no_audio(), Some(5.0)).await.unwrap_err();
        assert!(e.message.contains("mic server"), "{e}");
        assert!(e.message.contains("mic_server"),
                "the message has to name what to start: {e}");
        // Code 3, no server, and not 1, a server that broke.
        assert_eq!(e.code, crate::cli::exit::NO_SERVER, "{e}");
        assert!(t0.elapsed() < Duration::from_secs(4),
                "it waited out the window instead of failing on the connection: {:?}",
                t0.elapsed());
    }
}
