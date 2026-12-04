//! The framing values of the microphone path, in one struct, and this module's server
//! identity.
//!
//! The rate, the frame length, the pre-roll (the audio from before the VAD's onset, sent in
//! front of an utterance) and the speech thresholds only mean something together:
//! `vad_silence_ms` becomes a frame count through the frame length, and a sample count is a
//! duration only at a rate. `mic_server` declares the values it runs on in `ready`, and
//! every subscriber adopts them.

use serde::{Deserialize, Serialize};

/// This module's server. `server_core` derives every name and the URL from it, so the
/// address the server binds and the one a client dials cannot differ. Here and not in
/// `host` or `client`, which are behind features.
///
/// Port 41772: out of the 8000s and below 49152, where the Windows ephemeral range starts
/// (docs/history.md, section "Port 41772, after 8772 was taken (2026-09-05)").
///
/// `marker: None`: this module has no worker script, so its config file marks its root.
pub const SERVER_ID: server_core::ServerId = server_core::ServerId {
    module: "audio",
    name: "mic",
    label: "mic",
    marker: None,
    host: "127.0.0.1",
    port: 41772,
};

/// Capture and VAD configuration: seven scalars, `Copy`. The host config's `[audio]`
/// table overrides it key by key.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AudioConfig {
    /// The rate the input device is opened at, in Hz; a device that cannot deliver it is
    /// resampled in the capture callback (`mic.rs`). Silero V5 wants 16000; nothing else
    /// has been calibrated. `mic_server` refuses to start on a pair of this and
    /// `mic_chunk_samples` the VAD does not run (`vad::check_framing`).
    pub sample_rate: u32,

    /// Samples per VAD frame: 32 ms at 16 kHz, the chunk the Silero V5 ONNX graph is
    /// built for. A property of the model, not a tuning knob, and `mic_server` refuses to
    /// start on a pair of this and `sample_rate` the VAD does not run.
    pub mic_chunk_samples: u32,

    /// The floor below which a consumer drops a segment, an utterance or a piece of a long
    /// one as the socket carries it, untranscribed, as a click on the desk. Nothing in
    /// this crate drops on it: `vad_min_speech_ms` plus the trailing silence already make
    /// every emitted segment far longer.
    pub min_audio_samples: u32,

    /// Frames of lead-in kept before onset, which Silero reports late, so the first word
    /// arrives whole (docs/history.md, section "Pre-roll: ~800 ms, because Silero is late
    /// by design").
    pub preroll_frames: usize,

    /// Silence, in ms, that ends a recording: the pause a person is allowed mid-sentence
    /// (docs/history.md, section "`vad_silence_ms`: 1500 in the module, 2300 on one desk").
    pub vad_silence_ms: u32,

    /// Minimum speech, in ms, for a recording to be worth emitting. Rejects a cough or
    /// a keystroke that tripped one frame of the detector.
    pub vad_min_speech_ms: u32,

    /// Silero speech probability above which a frame counts as speech (0.0-1.0).
    pub vad_speech_threshold: f32,
}

impl Default for AudioConfig {
    /// The calibrated values. The shipped `mic_server.toml` overrides none, so an
    /// operator's tuning stays apart from the module's calibration, the operator being the
    /// person who runs the servers on a machine.
    fn default() -> Self {
        Self {
            sample_rate: 16000,
            mic_chunk_samples: 512,
            // 0.1 s at 16 kHz.
            min_audio_samples: 1600,
            // 25 frames of 32 ms, about 800 ms.
            preroll_frames: 25,
            // 2300 suited one speaker; it is a commented example in mic_server.toml.
            vad_silence_ms: 1500,
            vad_min_speech_ms: 300,
            // Silero's midpoint.
            vad_speech_threshold: 0.5,
        }
    }
}

impl AudioConfig {
    /// Milliseconds one VAD frame covers. The VAD loop's frame counts derive from it.
    pub fn ms_per_frame(&self) -> u32 {
        (self.mic_chunk_samples as f64 / self.sample_rate.max(1) as f64 * 1000.0) as u32
    }

    /// Consecutive silent frames that end a recording.
    pub fn silence_frames_needed(&self) -> u32 {
        self.vad_silence_ms / self.ms_per_frame().max(1)
    }

    /// Speech frames a recording needs before it is emitted at all.
    pub fn min_speech_frames(&self) -> u32 {
        self.vad_min_speech_ms / self.ms_per_frame().max(1)
    }

    /// Milliseconds of lead-in the pre-roll ring holds when it is full.
    pub fn preroll_ms(&self) -> f64 {
        self.preroll_frames as f64 * self.mic_chunk_samples as f64
            / self.sample_rate.max(1) as f64
            * 1000.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Pins the calibrated values: a change here changes how every subscriber's audio is
    /// framed.
    #[test]
    fn the_defaults_are_the_values_that_were_calibrated() {
        let c = AudioConfig::default();
        assert_eq!(c.sample_rate, 16000);
        assert_eq!(c.mic_chunk_samples, 512);
        assert_eq!(c.min_audio_samples, 1600);
        assert_eq!(c.preroll_frames, 25);
        assert_eq!(c.vad_silence_ms, 1500);
        assert_eq!(c.vad_min_speech_ms, 300);
        assert_eq!(c.vad_speech_threshold, 0.5);
    }

    #[test]
    fn frame_timing_at_16khz() {
        assert_eq!(AudioConfig::default().ms_per_frame(), 32, "512 samples at 16kHz should be 32ms");
    }

    #[test]
    fn silence_frames_needed_calculation() {
        // 1500ms / 32ms = 46 frames
        assert_eq!(AudioConfig::default().silence_frames_needed(), 46);
    }

    #[test]
    fn min_speech_frames_calculation() {
        // 300ms / 32ms = 9 frames
        assert_eq!(AudioConfig::default().min_speech_frames(), 9);
    }

    #[test]
    fn preroll_is_about_800ms() {
        let ms = AudioConfig::default().preroll_ms();
        assert!((ms - 800.0).abs() < 1.0, "pre-roll should be ~800ms, got {}ms", ms);
    }

    #[test]
    fn every_emitted_segment_clears_min_audio_samples() {
        // Why this crate does not check `min_audio_samples`: the shortest segment the VAD
        // can emit is min_speech_frames plus the silence that ended it, an order of
        // magnitude above the floor.
        let cfg = AudioConfig::default();
        let shortest_frames = cfg.min_speech_frames() + cfg.silence_frames_needed();
        let shortest_samples = shortest_frames * cfg.mic_chunk_samples;
        assert!(
            shortest_samples > cfg.min_audio_samples * 10,
            "shortest emittable segment {} samples vs floor {}",
            shortest_samples, cfg.min_audio_samples,
        );
    }

    #[test]
    fn zero_sample_rate_does_not_divide_by_zero() {
        let cfg = AudioConfig { sample_rate: 0, ..AudioConfig::default() };
        // Garbage in, but no panic: a misconfigured rate must fail as a bad device
        // open, not as a divide-by-zero inside the VAD loop.
        let _ = cfg.ms_per_frame();
        let _ = cfg.silence_frames_needed();
        let _ = cfg.min_speech_frames();
        let _ = cfg.preroll_ms();
    }

    #[test]
    fn config_is_copy_and_comparable() {
        let cfg = AudioConfig::default();
        let copy = cfg;
        assert_eq!(cfg, copy);
        assert!(format!("{:?}", cfg).contains("16000"));
    }
}
