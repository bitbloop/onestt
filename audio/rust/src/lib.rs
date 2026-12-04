//! `audio_core`: the microphone half of a voice path. Sound goes in and utterances
//! come out.
//!
//! `mic::MicCapture` pushes int16 PCM from a cpal input device into a lock-free SPSC
//! ring. `vad_thread::VadThread` reads it on its own OS thread, runs Silero V5
//! (`vad::RustVad`) on each frame, and emits [`VadEvent::SpeechStart`] at onset and
//! [`VadEvent::SpeechEnd`] with the utterance, pre-roll (the audio from before the onset)
//! included, at offset.
//! `capture::AudioCapture` owns that pair and opens, swaps and closes the device.
//! [`config::AudioConfig`] holds the framing values, which `mic_server` declares and a
//! subscriber adopts; [`protocol`] holds the frames both sides write and read.
//!
//! One process opens the microphone: `mic_server` (feature `server`), through `hub`.
//! Every other process subscribes through `client::AudioSubscription` (feature `client`).
//! cpal, ringbuf and the VAD sit behind `capture`, so a subscriber built with
//! `default-features = false, features = ["client"]` does not link the code that opens a
//! device.
//!
//! The conversation is not here: an RMS floor, a voice switch, echo screening, a trigger
//! word and barge-in ordering (barge-in: a person talking while the machine's speaker
//! plays, and being heard) are an application's policy. Nothing in this crate imports
//! `stt_core` or a consumer.
//!
//! The two echo rules sit beside the code they guard: the producer `Mutex` in `mic` and
//! the absent `speaker_active` flag in `vad_thread`.

pub mod config;
pub mod event;
pub mod protocol;

#[cfg(feature = "capture")]
pub mod capture;
#[cfg(feature = "capture")]
pub mod mic;
#[cfg(feature = "capture")]
pub mod vad;
#[cfg(feature = "capture")]
pub mod vad_thread;

#[cfg(feature = "client")]
pub mod client;
#[cfg(feature = "host")]
pub mod host;
#[cfg(feature = "server")]
pub mod hub;

pub use config::{AudioConfig, SERVER_ID};
pub use event::VadEvent;

#[cfg(feature = "capture")]
pub use capture::AudioCapture;
#[cfg(feature = "capture")]
pub use mic::{MicCapture, MicError, RingConsumer, list_input_devices, samples_to_bytes};
#[cfg(feature = "capture")]
pub use vad_thread::VadThread;
