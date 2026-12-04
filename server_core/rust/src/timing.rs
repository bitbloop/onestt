//! When a request arrived, when its reply left, and which turn both belong to.
//!
//! One spoken turn crosses several processes, each logging its own duration. Splitting a
//! slow turn into "the model was slow" and "the audio sat in a socket" takes three things,
//! which the STT socket carries; the audio socket carries none, and `mic_server` stamps
//! nothing:
//!
//! 1. **A turn id**, minted where the turn begins and carried on every request, so two
//!    concurrent turns are not read as one slow one.
//! 2. **Epoch milliseconds**, the wall clock processes on one machine share. `Instant`
//!    means nothing across a process boundary.
//! 3. **`t_recv` and `t_sent` on the reply**: only the server knows how much of a round
//!    trip was queue and how much was work.
//!
//! ## These fields never reach a speaker
//!
//! They sit beside the payload, never inside it: a timestamp inside the text would be
//! read aloud. [`stamp_reply`] only adds fields, and `stt_server` has a test that the
//! transcript is byte-identical before and after stamping.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;

/// The turn this frame belongs to.
pub const TURN_FIELD: &str = "turn";
/// Epoch millis when the server received the request this is a reply to.
const RECV_FIELD: &str = "t_recv";
/// Epoch millis when the server sent this reply.
const SENT_FIELD: &str = "t_sent";

/// Milliseconds since the Unix epoch, the one clock separate processes can compare;
/// nothing measured here is interesting below a millisecond. A clock before 1970 reads
/// as 0 rather than panicking: a wrong timestamp is only a bad diagnostic.
pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// A fresh turn id: `t-<pid>-<n>`.
///
/// The pid separates concurrent processes and the counter separates turns within one.
/// These are correlation handles for one machine's logs, short enough to paste into a
/// search, and nothing persists them.
pub fn new_turn_id() -> String {
    static N: AtomicU64 = AtomicU64::new(0);
    format!("t-{:x}-{:x}", std::process::id(), N.fetch_add(1, Ordering::Relaxed))
}

/// One request's clock, from the server's side.
///
/// Built the moment a request is recognised, before any queueing, lock or work, because
/// the time from then to the reply is what a client cannot measure.
#[derive(Debug, Clone)]
pub struct Handling {
    /// Epoch millis when the request arrived.
    pub recv_ms: u64,
    /// The turn it belongs to, if the client stated one.
    pub turn: Option<String>,
}

impl Handling {
    /// Start the clock and adopt the caller's turn id, reading both off the request frame.
    pub fn began(request: &Value) -> Self {
        Self { recv_ms: now_ms(), turn: read_turn(request) }
    }

    /// Start the clock for a frame that carries no turn.
    pub fn now() -> Self {
        Self { recv_ms: now_ms(), turn: None }
    }

    /// Start the clock for a turn already read off an earlier frame.
    ///
    /// For a request that spans two frames: the STT wire states the turn on a text header
    /// and the audio follows, and the clock starts when the audio arrives.
    pub fn for_turn(turn: Option<String>) -> Self {
        Self { recv_ms: now_ms(), turn }
    }

    /// How long this request has been in the server's hands.
    pub fn elapsed_ms(&self) -> u64 {
        now_ms().saturating_sub(self.recv_ms)
    }

    /// Stamp a reply with this request's clock. Adds fields and touches nothing already
    /// on the frame.
    pub fn stamp(&self, frame: &mut Value) {
        stamp_reply(frame, self.turn.as_deref(), self.recv_ms);
    }

    /// The turn id for a log line, or a placeholder when the client stated none.
    pub fn tag(&self) -> &str {
        self.turn.as_deref().unwrap_or("t-?")
    }
}

/// Add the turn and the two timestamps to a reply frame, in place.
///
/// A no-op on anything that is not a JSON object, because the client still needs that
/// frame.
pub fn stamp_reply(frame: &mut Value, turn: Option<&str>, recv_ms: u64) {
    let Some(obj) = frame.as_object_mut() else { return };
    if let Some(t) = turn {
        obj.insert(TURN_FIELD.into(), Value::String(t.to_string()));
    }
    obj.insert(RECV_FIELD.into(), Value::from(recv_ms));
    obj.insert(SENT_FIELD.into(), Value::from(now_ms()));
}

/// Put this turn id on an outgoing request, for a client that sends untyped frames.
///
/// The STT client here states its turn on the typed `ClientFrame::Transcribe`, so the
/// test `a_request_carries_its_turn_and_a_server_reads_it_back` is what exercises this
/// half, through [`Handling::began`] and the reply.
pub fn stamp_request(frame: &mut Value, turn: &str) {
    if let Some(obj) = frame.as_object_mut() {
        obj.insert(TURN_FIELD.into(), Value::String(turn.to_string()));
    }
}

/// The turn id a frame states, if any.
fn read_turn(frame: &Value) -> Option<String> {
    frame.get(TURN_FIELD).and_then(|v| v.as_str()).map(str::to_string)
}

/// One of the two timestamps a reply states, if any.
fn read_ms(frame: &Value, field: &str) -> Option<u64> {
    frame.get(field).and_then(|v| v.as_u64())
}

/// What a client can learn from a stamped reply that it could not time itself: one hop, a
/// request's round trip to one server, split into the time the server had it and the rest.
///
/// On a singleton where every client waits behind one worker, a round trip that is almost
/// all queue and one that is almost all work look the same from outside.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Hop {
    /// Round trip as the CLIENT saw it, request sent to reply received.
    pub round_trip_ms: u64,
    /// Time the SERVER had it, arrival to reply.
    pub server_ms: u64,
}

impl Hop {
    /// What the round trip cost outside the server: the socket, the scheduler and the
    /// client's own dispatch. Saturating, because two clocks read a microsecond apart can
    /// give a negative that is really zero.
    pub fn transit_ms(&self) -> u64 {
        self.round_trip_ms.saturating_sub(self.server_ms)
    }

    /// Read a stamped reply, given when the client sent the request.
    pub fn from_reply(reply: &Value, sent_at_ms: u64) -> Option<Self> {
        let recv = read_ms(reply, RECV_FIELD)?;
        let sent = read_ms(reply, SENT_FIELD)?;
        Some(Self {
            round_trip_ms: now_ms().saturating_sub(sent_at_ms),
            server_ms: sent.saturating_sub(recv),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_turn_id_is_unique_within_a_process_and_names_the_process() {
        let a = new_turn_id();
        let b = new_turn_id();
        assert_ne!(a, b, "two turns must not share an id");
        let pid = format!("{:x}", std::process::id());
        assert!(a.starts_with(&format!("t-{pid}-")), "{a}");
        assert!(a.len() < 24, "a correlation handle somebody pastes into grep: {a}");
    }

    #[test]
    fn the_clock_is_epoch_millis_and_moves_forward() {
        let t = now_ms();
        // A sanity check: anything before 2020 means the clock is wrong.
        assert!(t > 1_577_836_800_000, "{t}");
        assert!(now_ms() >= t);
    }

    /// Stamping adds fields and changes nothing already there. A timestamp inside `text`
    /// would be read aloud.
    #[test]
    fn stamping_never_touches_the_payload() {
        let spoken = "the answer is forty two";
        let mut frame = json!({"type": "text", "text": spoken});
        stamp_reply(&mut frame, Some("t-1-0"), 1000);

        assert_eq!(frame["text"], spoken, "the payload must survive byte for byte");
        assert_eq!(frame["type"], "text");
        assert_eq!(frame[TURN_FIELD], "t-1-0");
        assert_eq!(frame[RECV_FIELD], 1000);
        assert!(frame[SENT_FIELD].as_u64().unwrap() >= 1000);
    }

    #[test]
    fn a_reply_with_no_turn_still_carries_its_timestamps() {
        let mut frame = json!({"type": "text", "text": ""});
        stamp_reply(&mut frame, None, 42);
        assert!(frame.get(TURN_FIELD).is_none(), "no turn stated, none invented");
        assert_eq!(frame[RECV_FIELD], 42);
    }

    /// A frame that cannot be stamped is still a frame the client needs.
    #[test]
    fn stamping_a_non_object_is_a_no_op_not_a_panic() {
        let mut frame = json!("just a string");
        stamp_reply(&mut frame, Some("t-1-0"), 1);
        assert_eq!(frame, json!("just a string"));
    }

    #[test]
    fn a_request_carries_its_turn_and_a_server_reads_it_back() {
        let mut req = json!({"type": "transcribe", "sample_rate": 16000});
        stamp_request(&mut req, "t-9-3");
        assert_eq!(req["sample_rate"], 16000, "the request's own fields are untouched");

        let h = Handling::began(&req);
        assert_eq!(h.turn.as_deref(), Some("t-9-3"));
        assert_eq!(h.tag(), "t-9-3");

        let mut reply = json!({"type": "text", "text": "hello"});
        h.stamp(&mut reply);
        assert_eq!(read_turn(&reply).as_deref(), Some("t-9-3"),
                   "the turn survives the round trip, which is the whole point");
        assert_eq!(reply["text"], "hello");
    }

    /// A client that states no turn still gets timestamps: `stt_mcp` mints one per call
    /// and per `listen` window, as `onestt` does, and an application that owns a
    /// conversation mints its own, while the examples state none and still need the hop
    /// split.
    #[test]
    fn an_unstated_turn_reads_as_a_placeholder_rather_than_a_missing_one() {
        let h = Handling::began(&json!({"type": "transcribe"}));
        assert!(h.turn.is_none());
        assert_eq!(h.tag(), "t-?");
    }

    /// The number a client cannot compute alone: how much of the round trip was queue.
    #[test]
    fn a_hop_separates_waiting_from_working() {
        let reply = json!({"type": "text", RECV_FIELD: 1_000_u64, SENT_FIELD: 1_200_u64});
        let hop = Hop { round_trip_ms: 500, server_ms: 200 };
        assert_eq!(hop.transit_ms(), 300);
        assert_eq!(read_ms(&reply, SENT_FIELD), Some(1_200));

        // Two clocks read microseconds apart must not produce a negative transit.
        let odd = Hop { round_trip_ms: 100, server_ms: 101 };
        assert_eq!(odd.transit_ms(), 0);
    }

    #[test]
    fn an_unstamped_reply_yields_no_hop_rather_than_a_wrong_one() {
        assert!(Hop::from_reply(&json!({"type": "text"}), now_ms()).is_none());
    }
}
