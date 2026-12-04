//! What a consumer of this crate receives: an onset, then the utterance.
//!
//! Outside `vad_thread` and the `capture` feature: `mic_server` takes it from the VAD
//! thread and a subscriber decodes it from the socket (`crate::client`), as one type.

/// Events from the microphone half to whoever consumes utterances. `Clone`: the hub
/// hands each subscriber its own copy.
#[derive(Clone, Debug, PartialEq)]
pub enum VadEvent {
    /// Speech onset; a UI shows its "..." indicator on it.
    SpeechStart,
    /// Speech ended, or filled [`crate::protocol::MAX_SEGMENT_SAMPLES`]: the utterance,
    /// pre-roll (the audio from before the onset) included, as int16 PCM at
    /// [`crate::config::AudioConfig::sample_rate`].
    SpeechEnd { samples: Vec<i16> },
}
