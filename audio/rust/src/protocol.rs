//! The frames on the audio socket, defined once for `mic_server` and every subscriber.
//! The wire text is docs/protocol.md, section "The audio socket".
//!
//! Audio is not a text frame: a [`ServerFrame::Segment`] header is followed by one binary
//! frame of int16 mono little-endian PCM.
//!
//! ## `ready` is the framing contract
//!
//! A subscriber adopts [`Ready`] ([`Ready::framing`]) and keeps no copy. A field missing
//! on the way in takes its value from [`Ready::default`], the module's own calibration, so
//! an old server does not hand a subscriber a zero to divide by.
//!
//! ## What the attributes carry
//!
//! - An empty or blank `device` is no device: `""`, `"  "`, `null` and absent all mean
//!   the system default.
//! - An absent `error.message` is still an error, and so is one that is not a string,
//!   which reads as absent.
//! - An absent `ready.protocol` is `0`, a server from before the field, which keeps a
//!   later version refusable rather than guessed at.
//!
//! `to_value` is the one way a frame becomes JSON, on both types and both sides.

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use tracing::warn;

use crate::config::AudioConfig;

/// The version of this protocol, declared on `ready`. Bumped when a frame changes in a
/// way a subscriber of the previous version cannot read; a new frame type or a new
/// optional field is not that.
pub const PROTOCOL: u32 = 1;

/// A segment on this protocol is mono.
const CHANNELS: u16 = 1;

/// …and int16, so two bytes a sample.
const SAMPLE_WIDTH: u16 = 2;

/// The most int16 samples one segment carries: 16 MiB of PCM, 524 s at 16 kHz. That is
/// the largest frame `AudioSubscription` reads (tokio-tungstenite's frame limit) and the
/// largest `stt_server` takes, so a segment reaches a subscriber and goes on as one
/// transcription. Sound with no silence in it for longer arrives as consecutive segments.
pub const MAX_SEGMENT_SAMPLES: usize = (16 << 20) / SAMPLE_WIDTH as usize;

/// `""`, blank and `null` all read as the system default.
fn device_or_none<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    Ok(Value::deserialize(d)?
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string))
}

/// What an `error` with no message means.
fn unnamed_error() -> String {
    "the mic server reported an error".to_string()
}

/// An `error`'s message, where anything but a string reads as absent: a frame that failed
/// to parse over it would never reach the request waiting on it.
fn message_or_unnamed<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    Ok(Value::deserialize(d)?.as_str().map_or_else(unnamed_error, str::to_string))
}

// ───────────────────────────── client -> server ─────────────────────────────

/// One text frame from a client.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientFrame {
    /// Attach to the microphone. `device` is honoured only if nothing is open yet, so a
    /// later subscriber does not override the first.
    Subscribe {
        #[serde(default, deserialize_with = "device_or_none")]
        device: Option<String>,
    },
    /// Detach without ending the session; `list_devices` still works afterwards.
    Unsubscribe,
    /// The input devices the server sees, and which one it is holding.
    ListDevices,
    /// Move the microphone, `None` meaning the system default. This changes it for every
    /// subscriber.
    SetDevice {
        #[serde(default, deserialize_with = "device_or_none")]
        device: Option<String>,
    },
    /// End the session.
    Stop,
    /// The utterance in progress, as the server holds it before a silence ends it.
    /// Answered with [`ServerFrame::Partial`], to the asker alone, and only while
    /// subscribed.
    SoFar,
}

impl ClientFrame {
    /// The frame as JSON, ready for the wire. A `None` device is written as an explicit
    /// `null`.
    pub fn to_value(&self) -> Value {
        to_value(self)
    }

    /// One text frame as this protocol reads it. Bytes that are not JSON and a `type`
    /// this version does not know are logged apart, and both return `None`: the server
    /// warns and ignores the frame rather than closing the connection.
    pub fn parse_text(text: &str) -> Option<Self> {
        let parsed: Value = match serde_json::from_str(text) {
            Ok(v) => v,
            Err(e) => {
                warn!("bad JSON from client: {}", e);
                return None;
            }
        };
        match Self::deserialize(&parsed) {
            Ok(f) => Some(f),
            Err(_) => {
                warn!("unknown request {}", parsed);
                None
            }
        }
    }
}

// ───────────────────────────── server -> client ─────────────────────────────

/// One input device, as the server sees it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InputDevice {
    pub name: String,
    #[serde(default)]
    pub is_default: bool,
}

/// The greeting: what a segment is, how it is segmented, and what protocol says so. Every
/// field has a default, so a greeting that states none reads as the module's calibration.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Ready {
    /// What the device is opened at, and therefore the rate every segment is in.
    pub sample_rate: u32,
    /// The wire format of a segment frame: mono…
    pub channels: u16,
    /// …16-bit, little-endian.
    pub sample_width: u16,
    /// One VAD frame. A subscriber sizing a buffer or a display in frames needs it.
    pub frame_samples: u32,
    /// How much audio before the onset a segment carries. A subscriber timing a "listen
    /// for N seconds" window is otherwise wrong by that much.
    pub preroll_frames: usize,
    /// The floor below which a segment is a click on the desk. The subscriber checks it,
    /// since it pays for what comes next.
    pub min_audio_samples: u32,
    /// What ends a recording…
    pub vad_silence_ms: u32,
    /// …what makes one worth emitting…
    pub vad_min_speech_ms: u32,
    /// …and what counts as speech.
    pub vad_speech_threshold: f32,
    /// [`PROTOCOL`]. `0` is a server that predates the field.
    pub protocol: u32,
}

impl Default for Ready {
    /// This module's own calibration, and a `protocol` of `0`, which means the server did
    /// not state one.
    fn default() -> Self {
        Self::of(&AudioConfig::default(), 0)
    }
}

impl Ready {
    /// The greeting a server sends, with `channels`, `sample_width` and `protocol` filled
    /// in.
    pub fn declare(cfg: &AudioConfig) -> Self {
        Self::of(cfg, PROTOCOL)
    }

    fn of(cfg: &AudioConfig, protocol: u32) -> Self {
        Self {
            sample_rate: cfg.sample_rate,
            channels: CHANNELS,
            sample_width: SAMPLE_WIDTH,
            frame_samples: cfg.mic_chunk_samples,
            preroll_frames: cfg.preroll_frames,
            min_audio_samples: cfg.min_audio_samples,
            vad_silence_ms: cfg.vad_silence_ms,
            vad_min_speech_ms: cfg.vad_min_speech_ms,
            vad_speech_threshold: cfg.vad_speech_threshold,
            protocol,
        }
    }

    /// The declared framing as an `AudioConfig`, which a subscriber adopts as its own.
    pub fn framing(&self) -> AudioConfig {
        AudioConfig {
            sample_rate: self.sample_rate,
            mic_chunk_samples: self.frame_samples,
            min_audio_samples: self.min_audio_samples,
            preroll_frames: self.preroll_frames,
            vad_silence_ms: self.vad_silence_ms,
            vad_min_speech_ms: self.vad_min_speech_ms,
            vad_speech_threshold: self.vad_speech_threshold,
        }
    }

    /// Whether a segment on this wire is the mono int16 this client decodes. Stereo or
    /// 8-bit audio read as mono int16 sounds like noise or half-speed speech, which looks
    /// like a broken microphone.
    pub fn is_mono_i16(&self) -> bool {
        self.channels == CHANNELS && self.sample_width == SAMPLE_WIDTH
    }
}

/// One text frame from the server.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerFrame {
    /// The greeting, sent the moment a client attaches. Build it with [`Ready::declare`].
    Ready(Ready),
    /// Attached. `device` is what the server is holding, which is not always what was
    /// asked for.
    Subscribed { device: Option<String>, subscribers: usize },
    /// Detached, session still open.
    Unsubscribed,
    /// Speech onset, for a "…" indicator. No audio follows this one.
    SpeechStart,
    /// An utterance follows, or a [`MAX_SEGMENT_SAMPLES`] piece of a longer one: the next
    /// binary frame is that many int16 samples.
    Segment { samples: usize },
    /// The answer to `so_far`: the next binary frame is that many int16 samples, the
    /// utterance since its onset with its pre-roll. `0`, with an empty frame, when none is
    /// in progress. Sent after every segment the server sent the asker before it.
    Partial { samples: usize },
    /// The answer to `list_devices`.
    Devices { devices: Vec<InputDevice>, current: Option<String> },
    /// The answer to `set_device`: what the server switched to.
    Device { device: Option<String> },
    /// Something failed.
    Error {
        #[serde(default = "unnamed_error", deserialize_with = "message_or_unnamed")]
        message: String,
    },
}

impl ServerFrame {
    /// The greeting for a hub running on this configuration.
    pub fn ready(cfg: &AudioConfig) -> Self {
        Self::Ready(Ready::declare(cfg))
    }

    /// The frame as JSON, ready for the wire.
    pub fn to_value(&self) -> Value {
        to_value(self)
    }

    /// One JSON frame as this protocol reads it. `None` is a frame this client has no use
    /// for, which is skipped rather than ending the subscription.
    pub fn parse(v: &Value) -> Option<Self> {
        Self::deserialize(v).ok()
    }
}

/// A frame as JSON. It cannot fail for these two types: plain data, no non-string map
/// keys, and the one float is a probability between 0 and 1.
fn to_value<T: Serialize>(frame: &T) -> Value {
    serde_json::to_value(frame).expect("a protocol frame is plain data and always serializes")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // ── the client's six verbs ──────────────────────────────────────────────

    #[test]
    fn the_protocol_parses_to_exactly_six_verbs() {
        assert_eq!(
            ClientFrame::parse_text(r#"{"type":"subscribe"}"#),
            Some(ClientFrame::Subscribe { device: None }),
        );
        assert_eq!(
            ClientFrame::parse_text(r#"{"type":"subscribe","device":"Headset"}"#),
            Some(ClientFrame::Subscribe { device: Some("Headset".into()) }),
        );
        assert_eq!(
            ClientFrame::parse_text(r#"{"type":"unsubscribe"}"#),
            Some(ClientFrame::Unsubscribe),
        );
        assert_eq!(
            ClientFrame::parse_text(r#"{"type":"list_devices"}"#),
            Some(ClientFrame::ListDevices),
        );
        assert_eq!(
            ClientFrame::parse_text(r#"{"type":"set_device","device":"Mic"}"#),
            Some(ClientFrame::SetDevice { device: Some("Mic".into()) }),
        );
        assert_eq!(ClientFrame::parse_text(r#"{"type":"stop"}"#), Some(ClientFrame::Stop));
        assert_eq!(ClientFrame::parse_text(r#"{"type":"so_far"}"#), Some(ClientFrame::SoFar));
        assert!(ClientFrame::parse_text(r#"{"type":"transcribe"}"#).is_none());
        assert!(ClientFrame::parse_text("not json at all").is_none());
    }

    /// An empty, blank or absent device is the system default, not a device named "".
    #[test]
    fn an_empty_device_name_means_the_system_default() {
        for wire in [
            r#"{"type":"set_device","device":""}"#,
            r#"{"type":"set_device","device":null}"#,
            r#"{"type":"set_device"}"#,
            r#"{"type":"set_device","device":"  "}"#,
        ] {
            assert_eq!(
                ClientFrame::parse_text(wire),
                Some(ClientFrame::SetDevice { device: None }),
                "{wire}",
            );
        }
    }

    /// No device is written as an explicit `null`, not left out, so a server cannot read
    /// an absent field and a `null` differently.
    #[test]
    fn no_device_goes_on_the_wire_as_an_explicit_null() {
        assert_eq!(
            ClientFrame::Subscribe { device: None }.to_value(),
            json!({"type": "subscribe", "device": null}),
        );
        assert_eq!(
            ClientFrame::SetDevice { device: Some("Headset".into()) }.to_value(),
            json!({"type": "set_device", "device": "Headset"}),
        );
        assert_eq!(ClientFrame::Unsubscribe.to_value(), json!({"type": "unsubscribe"}));
    }

    // ── the greeting ────────────────────────────────────────────────────────

    #[test]
    fn ready_declares_every_number_a_subscriber_would_otherwise_copy() {
        let c = AudioConfig::default();
        let r = ServerFrame::ready(&c).to_value();
        assert_eq!(r["type"], "ready");
        assert_eq!(r["sample_rate"], c.sample_rate);
        assert_eq!(r["frame_samples"], c.mic_chunk_samples);
        assert_eq!(r["preroll_frames"], c.preroll_frames);
        assert_eq!(r["min_audio_samples"], c.min_audio_samples);
        assert_eq!(r["vad_silence_ms"], c.vad_silence_ms);
        assert_eq!(r["vad_min_speech_ms"], c.vad_min_speech_ms);
        assert_eq!(r["vad_speech_threshold"], c.vad_speech_threshold);
        // The wire format of a segment, for the decoder on the other side…
        assert_eq!(r["channels"], 1);
        assert_eq!(r["sample_width"], 2);
        // …and the version of the protocol all of it belongs to.
        assert_eq!(r["protocol"], PROTOCOL);
    }

    /// What a subscriber adopts is what the server declared, field for field.
    #[test]
    fn the_framing_a_subscriber_adopts_is_the_one_the_server_declared() {
        let c = AudioConfig {
            sample_rate: 48000,
            mic_chunk_samples: 1024,
            min_audio_samples: 4800,
            preroll_frames: 10,
            vad_silence_ms: 2300,
            vad_min_speech_ms: 500,
            vad_speech_threshold: 0.7,
        };
        let Some(ServerFrame::Ready(r)) = ServerFrame::parse(&ServerFrame::ready(&c).to_value())
        else {
            panic!("a greeting parses as a greeting")
        };
        assert_eq!(r.framing(), c);
        assert_eq!(r.protocol, PROTOCOL);
        assert!(r.is_mono_i16());
    }

    /// A server too old to declare anything leaves this module's own values, not a zero
    /// to divide by.
    #[test]
    fn a_greeting_that_declares_nothing_reads_as_the_modules_own_values() {
        let Some(ServerFrame::Ready(r)) = ServerFrame::parse(&json!({"type": "ready"})) else {
            panic!("a bare greeting is still a greeting")
        };
        assert_eq!(r.framing(), AudioConfig::default());
        assert_eq!(r.protocol, 0, "an undeclared version is 0, not version 0");
        assert!(r.is_mono_i16(), "and the decode instruction defaults to what it always was");
    }

    /// The Python subscriber spells the version by hand, since it imports nothing of this
    /// crate; held to [`PROTOCOL`] here.
    #[test]
    fn the_python_subscriber_speaks_the_protocol_this_module_declares() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../examples/subscribe.py");
        let src = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        let marker = "PROTOCOL =";
        let at = src
            .find(marker)
            .unwrap_or_else(|| panic!("no `{marker}` in {}", path.display()))
            + marker.len();
        let stated: u32 = src[at..]
            .trim_start()
            .split(|c: char| !c.is_ascii_digit())
            .next()
            .and_then(|d| d.parse().ok())
            .unwrap_or_else(|| panic!("no number after `{marker}` in {}", path.display()));
        assert_eq!(stated, PROTOCOL, "{} is stale", path.display());
    }

    /// A server declaring stereo is one whose segments this client would misread.
    #[test]
    fn a_greeting_declaring_something_other_than_mono_int16_says_so() {
        let Some(ServerFrame::Ready(r)) =
            ServerFrame::parse(&json!({"type": "ready", "channels": 2}))
        else {
            panic!("still a greeting")
        };
        assert!(!r.is_mono_i16());
    }

    // ── the rest of the server's frames ─────────────────────────────────────

    #[test]
    fn every_frame_parses_as_itself() {
        for f in [
            ClientFrame::Subscribe { device: Some("Headset".into()) },
            ClientFrame::Subscribe { device: None },
            ClientFrame::Unsubscribe,
            ClientFrame::ListDevices,
            ClientFrame::SetDevice { device: None },
            ClientFrame::Stop,
            ClientFrame::SoFar,
        ] {
            assert_eq!(ClientFrame::parse_text(&f.to_value().to_string()), Some(f));
        }
        for f in [
            ServerFrame::ready(&AudioConfig::default()),
            ServerFrame::Subscribed { device: Some("Headset".into()), subscribers: 2 },
            ServerFrame::Unsubscribed,
            ServerFrame::SpeechStart,
            ServerFrame::Segment { samples: 90112 },
            ServerFrame::Partial { samples: 24576 },
            ServerFrame::Partial { samples: 0 },
            ServerFrame::Devices {
                devices: vec![InputDevice { name: "Headset".into(), is_default: false }],
                current: None,
            },
            ServerFrame::Device { device: Some("Headset".into()) },
            ServerFrame::Error { message: "cannot open the microphone".into() },
        ] {
            assert_eq!(ServerFrame::parse(&f.to_value()), Some(f));
        }
    }

    /// The segment header, the onset and the device list, as they appear on the wire.
    #[test]
    fn the_segment_header_states_what_the_next_binary_frame_carries() {
        assert_eq!(
            ServerFrame::Segment { samples: 90112 }.to_value(),
            json!({"type": "segment", "samples": 90112}),
        );
        assert_eq!(ServerFrame::SpeechStart.to_value(), json!({"type": "speech_start"}));
        assert_eq!(
            ServerFrame::Partial { samples: 24576 }.to_value(),
            json!({"type": "partial", "samples": 24576}),
        );
        assert_eq!(ClientFrame::SoFar.to_value(), json!({"type": "so_far"}));
        assert_eq!(
            ServerFrame::Devices {
                devices: vec![InputDevice { name: "Headset".into(), is_default: true }],
                current: Some("Headset".into()),
            }
            .to_value(),
            json!({"type": "devices",
                   "devices": [{"name": "Headset", "is_default": true}],
                   "current": "Headset"}),
        );
    }

    /// A failure with no text is still a failure.
    #[test]
    fn an_error_with_no_message_still_says_something() {
        assert_eq!(
            ServerFrame::parse(&json!({"type": "error"})),
            Some(ServerFrame::Error { message: unnamed_error() }),
        );
    }

    /// A `message` that is not a string reads as absent and does not fail the frame: an
    /// `error` dropped whole would leave the request waiting on it to run to its timeout.
    #[test]
    fn an_error_whose_message_cannot_be_read_is_still_an_error() {
        for message in [json!(7), json!(null), json!({"text": "no input device"})] {
            assert_eq!(
                ServerFrame::parse(&json!({"type": "error", "message": message})),
                Some(ServerFrame::Error { message: unnamed_error() }),
                "message {message}",
            );
        }
    }

    /// A frame from the other direction does not parse. The two enums share a socket, so
    /// a server reading a `segment` as a request would be reading its own reply.
    #[test]
    fn one_direction_does_not_parse_as_the_other() {
        assert!(ClientFrame::parse_text(r#"{"type":"segment","samples":4}"#).is_none());
        assert!(ClientFrame::parse_text(r#"{"type":"partial","samples":4}"#).is_none());
        assert!(ServerFrame::parse(&json!({"type": "subscribe", "device": null})).is_none());
        assert!(ServerFrame::parse(&json!({"type": "so_far"})).is_none());
    }
}
