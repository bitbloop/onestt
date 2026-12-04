//! The frames on the STT socket: the one definition `stt_server` and every client share,
//! so a field name cannot differ between the two sides. The wire text, with what each
//! absent field means, is docs/protocol.md, section The STT socket.
//!
//! Audio is not here: PCM is the binary frame right after the [`ClientFrame::Transcribe`]
//! that announces it. Neither are the timing fields, which `server_core::timing` adds
//! beside the payload; the request's `turn`, the id a client mints for its requests, is the
//! exception, and a test below holds its name to `server_core::timing::TURN_FIELD`.
//!
//! `to_value` gives a `Value`, not a string, because the server stamps its replies after
//! building them. The tests below hold every variant to parsing as itself.

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use tracing::warn;

/// The version of the protocol below, declared on `ready`. Bumped when a frame changes in
/// a way a client of the previous version cannot read; a new frame type or optional field
/// is not that.
pub const PROTOCOL: u32 = 1;

/// The largest binary frame `stt_server` takes, 16 MiB: 524 s of 16 kHz mono. A message is
/// one frame, so this is also the most PCM one request carries and the most memory one
/// connection makes the server hold to receive it.
pub const MAX_PCM_BYTES: usize = 16 << 20;

// ───────────────────────── tolerant field readers ─────────────────────────
//
// One per kind of fallback, because `deserialize_with` takes a function and not a
// closure. Each reads the field as a `Value` first, so a field of the wrong type lands
// where an absent one does and does not fail the whole frame.

fn as_value<'de, D: Deserializer<'de>>(d: D) -> Result<Value, D::Error> {
    Value::deserialize(d)
}

/// A rate that is optional, where anything unreadable means "not stated". A whole number
/// too large for `u32` reads as `u32::MAX`, past every rate a server takes, so it is
/// refused as stated and never cut down into range.
fn rate_or_none<'de, D: Deserializer<'de>>(d: D) -> Result<Option<u32>, D::Error> {
    Ok(as_value(d)?.as_u64().map(|v| u32::try_from(v).unwrap_or(u32::MAX)))
}

/// A name that is optional, where the empty string means the same as absent.
fn name_or_none<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    Ok(as_value(d)?.as_str().filter(|s| !s.is_empty()).map(str::to_string))
}

/// Text that is expected, where anything unreadable is the empty string.
fn text_or_empty<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    Ok(as_value(d)?.as_str().unwrap_or_default().to_string())
}

/// What an `error` with no message means.
fn unnamed_error() -> String {
    "the STT server reported an error".to_string()
}

// The two numbers a `ready` states. A server too old to declare them leaves this module's
// own values in place.
fn declared_sample_rate() -> u32 {
    crate::config::SttConfig::default().sample_rate
}
fn declared_language() -> String {
    crate::config::SttConfig::default().language
}

// ───────────────────────────── client -> server ─────────────────────────────

/// One text frame from a client: the protocol's two verbs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientFrame {
    /// The next binary frame is audio at this rate. A `None` field is left off the wire.
    Transcribe {
        /// `None` is the rate `ready` declared.
        #[serde(
            default,
            deserialize_with = "rate_or_none",
            skip_serializing_if = "Option::is_none"
        )]
        sample_rate: Option<u32>,
        /// The caller's correlation handle, echoed back onto the reply untouched. See
        /// `server_core::timing`.
        #[serde(
            default,
            deserialize_with = "name_or_none",
            skip_serializing_if = "Option::is_none"
        )]
        turn: Option<String>,
    },
    /// End the session. The server keeps its worker for the next client.
    Stop,
}

impl ClientFrame {
    /// The frame as JSON, ready for the wire.
    pub fn to_value(&self) -> Value {
        to_value(self)
    }

    /// One text frame as this protocol reads it, or `None`. The log tells bytes that are
    /// not JSON from a `type` this version has no answer for.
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

/// One text frame from the server, without the timing fields it stamps on afterwards.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerFrame {
    /// The greeting, sent when a client attaches. Build it with [`ServerFrame::ready`],
    /// which fills in the protocol version.
    Ready {
        /// The rate the client should capture at.
        #[serde(default = "declared_sample_rate")]
        sample_rate: u32,
        /// What the model is being asked for.
        #[serde(default = "declared_language", deserialize_with = "text_or_empty")]
        language: String,
        /// [`PROTOCOL`]. `0`, absent, is a server that predates the field. No tolerant
        /// reader: a version that cannot be read cannot be checked, so it fails the frame.
        #[serde(default)]
        protocol: u32,
    },
    /// What was said. **An empty string is a valid answer, not an error.**
    Text {
        #[serde(default, deserialize_with = "text_or_empty")]
        text: String,
    },
    /// Something else: the worker could not be started or the model could not be loaded
    /// at all, the header's rate is outside what the server takes, the worker failed or
    /// timed out on the audio, or audio arrived with no header. A text frame the server
    /// cannot read is logged and gets no reply.
    Error {
        #[serde(default = "unnamed_error", deserialize_with = "text_or_empty")]
        message: String,
    },
}

impl ServerFrame {
    /// The greeting, with this protocol's version filled in.
    pub fn ready(sample_rate: u32, language: String) -> Self {
        Self::Ready { sample_rate, language, protocol: PROTOCOL }
    }

    /// The frame as JSON, ready for the wire.
    pub fn to_value(&self) -> Value {
        to_value(self)
    }

    /// One JSON frame as this protocol reads it. `None` is a frame this client has no use
    /// for, which is skipped and does not end the request.
    pub fn parse(v: &Value) -> Option<Self> {
        Self::deserialize(v).ok()
    }
}

/// A frame as JSON.
///
/// Infallible for these two types: plain data, no non-string map keys, no floats.
fn to_value<T: Serialize>(frame: &T) -> Value {
    serde_json::to_value(frame).expect("a protocol frame is plain data and always serializes")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // ── the client's two verbs ──────────────────────────────────────────────

    #[test]
    fn the_protocol_parses_to_exactly_two_verbs() {
        assert_eq!(
            ClientFrame::parse_text(r#"{"type":"transcribe","sample_rate":48000}"#),
            Some(ClientFrame::Transcribe { sample_rate: Some(48000), turn: None }),
        );
        // No rate is the rate `ready` declared; the client keeps no copy of it.
        assert_eq!(
            ClientFrame::parse_text(r#"{"type":"transcribe"}"#),
            Some(ClientFrame::Transcribe { sample_rate: None, turn: None }),
        );
        // The turn is the caller's, optional, and rides on the header.
        assert_eq!(
            ClientFrame::parse_text(r#"{"type":"transcribe","turn":"t-3-9"}"#),
            Some(ClientFrame::Transcribe { sample_rate: None, turn: Some("t-3-9".into()) }),
        );
        assert_eq!(ClientFrame::parse_text(r#"{"type":"stop"}"#), Some(ClientFrame::Stop));
        assert!(ClientFrame::parse_text(r#"{"type":"say","text":"hi"}"#).is_none());
        assert!(ClientFrame::parse_text("not json at all").is_none());
    }

    /// A field of the wrong type reads as absent and does not fail the whole frame: the
    /// header still means "the next binary frame is audio".
    #[test]
    fn an_unreadable_field_reads_as_unstated() {
        assert_eq!(
            ClientFrame::parse_text(r#"{"type":"transcribe","sample_rate":"fast","turn":7}"#),
            Some(ClientFrame::Transcribe { sample_rate: None, turn: None }),
        );
        // So does an empty turn, which a caller with none to name would send.
        assert_eq!(
            ClientFrame::parse_text(r#"{"type":"transcribe","turn":""}"#),
            Some(ClientFrame::Transcribe { sample_rate: None, turn: None }),
        );
    }

    /// A rate too large for 32 bits reads as `u32::MAX`, past every rate the server takes,
    /// and not as its low 32 bits: 4294983296 is 2^32 + 16000.
    #[test]
    fn a_rate_too_large_for_32_bits_is_not_cut_into_range() {
        assert_eq!(
            ClientFrame::parse_text(r#"{"type":"transcribe","sample_rate":4294983296}"#),
            Some(ClientFrame::Transcribe { sample_rate: Some(u32::MAX), turn: None }),
        );
    }

    /// Nothing a client does not state reaches the wire: a `null` sample_rate would read
    /// as a rate and not as an unstated one.
    #[test]
    fn an_unstated_field_is_left_off_the_wire() {
        assert_eq!(
            ClientFrame::Transcribe { sample_rate: None, turn: None }.to_value(),
            json!({"type": "transcribe"}),
        );
        assert_eq!(
            ClientFrame::Transcribe { sample_rate: Some(16000), turn: Some("t-1-0".into()) }
                .to_value(),
            json!({"type": "transcribe", "sample_rate": 16000, "turn": "t-1-0"}),
        );
        assert_eq!(ClientFrame::Stop.to_value(), json!({"type": "stop"}));
    }

    /// The request's turn and the reply's turn are one field name, written by two
    /// modules: this enum on the way out, `server_core::timing` on the way back. A rename
    /// on one side alone would be a turn id that stopped correlating.
    #[test]
    fn the_headers_turn_is_the_field_the_timing_module_stamps() {
        let header = ClientFrame::Transcribe { sample_rate: None, turn: Some("t-1-0".into()) }
            .to_value();
        assert!(
            header.get(server_core::timing::TURN_FIELD).is_some(),
            "the header must state the turn under the name the reply carries it under: {header}",
        );
    }

    // ── the server's three frames ───────────────────────────────────────────

    #[test]
    fn the_greeting_declares_the_protocol_it_speaks() {
        let r = ServerFrame::ready(16000, "en".into()).to_value();
        assert_eq!(r, json!({"type": "ready", "sample_rate": 16000, "language": "en",
                             "protocol": PROTOCOL}));
    }

    /// A server too old to declare anything leaves this module's own values in place, not
    /// a zero a client would record at.
    #[test]
    fn a_greeting_that_declares_nothing_reads_as_the_modules_own_values() {
        let d = crate::config::SttConfig::default();
        assert_eq!(
            ServerFrame::parse(&json!({"type": "ready"})),
            Some(ServerFrame::Ready {
                sample_rate: d.sample_rate,
                language: d.language,
                protocol: 0,
            }),
            "and protocol 0, which is what says the server predates the field",
        );
    }

    /// A version that cannot be read is not read as `0`, a server that predates the field:
    /// the frame does not parse, and the client refuses the greeting.
    #[test]
    fn a_greeting_whose_version_cannot_be_read_does_not_parse() {
        for protocol in [json!("1"), json!(-1), json!(1.5), json!(null), json!(u64::MAX)] {
            assert_eq!(
                ServerFrame::parse(&json!({"type": "ready", "protocol": protocol})),
                None,
                "protocol {protocol}",
            );
        }
    }

    /// Silence is an answer on the frame too: a `text` frame with no text is an empty
    /// transcript, not a malformed frame.
    #[test]
    fn an_empty_transcript_is_a_text_frame() {
        assert_eq!(
            ServerFrame::parse(&json!({"type": "text"})),
            Some(ServerFrame::Text { text: String::new() }),
        );
        assert_eq!(
            ServerFrame::parse(&json!({"type": "error"})),
            Some(ServerFrame::Error { message: unnamed_error() }),
            "a failure with no text is still a failure",
        );
    }

    /// The stamped fields are not part of the frame and do not stop it parsing. This is
    /// what a client reads off the wire, and its hop with it: the round trip to the server,
    /// split into the time the server had the request and the rest.
    #[test]
    fn a_stamped_reply_still_reads_as_the_frame_it_is() {
        let mut wire = ServerFrame::Text { text: "hello".into() }.to_value();
        server_core::timing::stamp_reply(&mut wire, Some("t-5-2"), 1_700_000_000_000);
        assert_eq!(
            ServerFrame::parse(&wire),
            Some(ServerFrame::Text { text: "hello".into() }),
        );
        assert_eq!(wire["turn"], "t-5-2", "and the stamps are still on the wire for the hop");
        assert!(wire["t_sent"].as_u64().is_some());
    }

    /// Every variant survives the round trip it makes in production: built here,
    /// serialized, read back by the other side.
    #[test]
    fn every_frame_parses_as_itself() {
        for f in [
            ClientFrame::Transcribe { sample_rate: Some(48000), turn: Some("t-2-1".into()) },
            ClientFrame::Transcribe { sample_rate: None, turn: None },
            ClientFrame::Stop,
        ] {
            assert_eq!(ClientFrame::parse_text(&f.to_value().to_string()), Some(f));
        }
        for f in [
            ServerFrame::ready(16000, "en".into()),
            ServerFrame::Text { text: String::new() },
            ServerFrame::Text { text: "what was said".into() },
            ServerFrame::Error { message: "STT unavailable".into() },
        ] {
            assert_eq!(ServerFrame::parse(&f.to_value()), Some(f));
        }
    }

    /// A frame from the other direction is not one of ours. The two enums share a socket,
    /// so a server reading a `text` as a request would be reading its own reply.
    #[test]
    fn one_direction_does_not_parse_as_the_other() {
        assert!(ClientFrame::parse_text(r#"{"type":"text","text":"hi"}"#).is_none());
        assert!(ServerFrame::parse(&json!({"type": "transcribe"})).is_none());
    }
}
