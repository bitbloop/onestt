//! `stt_core`: speech to text. PCM goes in and text comes out.
//!
//! [`config::SttConfig`] holds the knobs and their calibrated values. `pipeline` is the
//! worker protocol and the PCM conversion that feeds it. `protocol` is the socket frames
//! the server writes and every client reads. `host` (feature `host`) is what a process
//! owning a worker needs. `wav` reads the one container format the module takes.
//!
//! The two drivers both client binaries call: `transcribe::transcribe_file` (feature
//! `client`) and `listen::listen_window` (feature `listen`), whose module doc states the
//! bounds of a window on the room. `cli` is what both answer with, and the exit codes.
//!
//! **No other domain crate stands between this one and its worker**: it reaches it through
//! `worker_core`, a domain-free peer. Its one domain dependency is `audio_core` under
//! `listen`, with capture off, for the audio socket's client.
//!
//! **STT runs on the CPU, and nothing here can ask for otherwise**: docs/history.md,
//! section STT on the CPU: 4-12x, measured 2026-08-02.
//!
//! Consumers: the `stt_server` binary (feature `server`), and any application that talks
//! to it through `client::SttClient` (feature `client`) and loads no model of its own.
//! Nothing here imports an application that uses it.

pub mod config;
pub use config::SERVER_ID;
#[cfg(feature = "client")]
pub mod client;
pub mod cli;
#[cfg(feature = "host")]
pub mod host;
#[cfg(feature = "listen")]
pub mod listen;
pub mod pipeline;
pub mod protocol;
#[cfg(feature = "client")]
pub mod transcribe;
pub mod wav;
