//! What STT runs: the model values, in the module that runs them.
//!
//! The worker has no defaults of its own and refuses to start without these values, so
//! this struct is the one place they are set.

use serde::{Deserialize, Serialize};

/// This module's server: its name, address and port.
///
/// `server_core` derives every other name from it, so the address the server binds and
/// the one a client dials cannot differ. It sits here because `host` and `client` are
/// behind features. The derived names: server_core/README.md, section One identity per module.
///
/// The marker is the worker script, which tells this module's directory apart from one
/// that only holds a TOML of the same name.
pub const SERVER_ID: server_core::ServerId = server_core::ServerId {
    module: "stt",
    name: "stt",
    label: "STT",
    marker: Some("python/worker_stt.py"),
    host: "127.0.0.1",
    port: 8771,
};

/// The STT knob set and its calibrated values. The host config's `[stt]` table overrides
/// it key by key.
///
/// **No device field: STT runs on the CPU**, for the reason in docs/history.md,
/// section STT on the CPU: 4-12x, measured 2026-08-02.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SttConfig {
    /// Whisper model size: tiny, base, small, medium, large-v3, large-v3-turbo, the
    /// English-only `.en` builds of the first four, or `auto`. `auto` loads the most
    /// accurate rung of the ladder in `transcriber.py` (its candidate models in order, each
    /// one a rung) whose decode of the longest request this machine is timed to answer
    /// inside the host's read bound, at each worker start:
    /// docs/history.md, section The default model is picked for the machine (2026-12-02).
    /// Its first rung, `medium.en`, made the fewest errors of five on an accented speaker:
    /// docs/history.md, section The shipped model, measured on an accented speaker (2026-11-11).
    pub model: String,
    /// The CTranslate2 quantization, which must be one the CPU can run; `int8` is the
    /// CPU-native one. `transcriber.py` holds the valid values beside the loader.
    pub compute_type: String,
    /// Language code handed to Whisper. Empty is not auto-detect: a per-utterance guess on
    /// 2-second segments (each an utterance, or a piece of a long one, as `listen` sends
    /// them) puts a transcript in the wrong alphabet.
    pub language: String,
    /// The rate a client should capture at, declared in the server's `ready` frame:
    /// Whisper's own 16 kHz, so recording at it costs no resample. `transcriber.py`
    /// resamples any other rate to `SAMPLE_RATE`.
    pub sample_rate: u32,
}

impl Default for SttConfig {
    fn default() -> Self {
        Self {
            model: "auto".into(),
            compute_type: "int8".into(),
            language: "en".into(),
            sample_rate: 16000,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The shipped values, pinned: the model the machine's own timing picks, and the
    /// CPU-native quantization.
    #[test]
    fn the_shipped_defaults_are_the_cpu_shaped_ones() {
        let c = SttConfig::default();
        assert_eq!(c.model, "auto");
        assert_eq!(c.compute_type, "int8");
        assert_eq!(c.language, "en");
        assert_eq!(c.sample_rate, 16000);
    }

    /// The quantization is one the CPU can run. A half-precision type means nothing on
    /// this device, and `transcriber.py` would coerce it.
    #[test]
    fn the_default_quantization_is_a_cpu_one() {
        let c = SttConfig::default();
        assert!(["int8", "int8_float32", "int16", "float32"].contains(&c.compute_type.as_str()));
    }
}
