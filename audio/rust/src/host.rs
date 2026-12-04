//! `mic_server`'s configuration: `mic_server.toml` plus `MIC_SERVER__*`, found the
//! way every module's is (`server_core::config_path`). Behind the `host` feature, so a
//! subscriber links none of it.

use figment::{Figment, providers::{Data, Env, Format, Serialized, Toml}};
use serde::{Deserialize, Serialize};

use crate::config::{AudioConfig, SERVER_ID};

// ───────────────────────────── configuration ─────────────────────────────

/// Everything a host is configured with: where to listen, which device to open when the
/// first subscriber attaches, and the framing values.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ServerConfig {
    pub host: String,
    pub port: u16,
    /// The input device to open first, by cpal's name; empty is the system default.
    /// `set_device` moves it at runtime, and the server does not save that choice. Set it
    /// for a machine whose default input is the wrong one.
    pub device: String,
    pub audio: AudioConfig,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            host: SERVER_ID.host.into(),
            port: SERVER_ID.port,
            device: String::new(),
            audio: AudioConfig::default(),
        }
    }
}

impl ServerConfig {
    /// Compiled defaults, then `mic_server.toml`, then `MIC_SERVER__*`.
    // figment's error is large; this runs once at startup, so it is not boxed.
    #[allow(clippy::result_large_err)]
    pub fn load() -> Result<Self, figment::Error> {
        Self::figment(Toml::file(config_path()))
            .merge(Env::prefixed(&SERVER_ID.env_prefix()).split("__"))
            .extract()
    }

    /// The compiled defaults with one TOML layer over them. figment unions tables key by
    /// key, so an `[audio]` table naming one knob leaves the others at
    /// [`AudioConfig::default`]'s values.
    fn figment(toml: Data<Toml>) -> Figment {
        Figment::from(Serialized::defaults(ServerConfig::default())).merge(toml)
    }

    /// The device to open first, or `None` for the system default.
    pub fn initial_device(&self) -> Option<String> {
        (!self.device.trim().is_empty()).then(|| self.device.clone())
    }
}

/// Where `mic_server.toml` is, through [`server_core::config_path`], so a caller never
/// names the environment variable.
pub fn config_path() -> String {
    server_core::config_path(&SERVER_ID)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    /// A config that names no knob runs the module's values.
    #[test]
    fn an_empty_config_is_exactly_the_module_defaults() {
        let cfg: ServerConfig = ServerConfig::figment(Toml::string(""))
            .extract()
            .expect("an empty config parses");
        assert_eq!(cfg.audio, AudioConfig::default());
    }

    /// One `[audio]` key per knob, through the chain `load` runs: each reaches its own
    /// field and leaves the other six at the module's values.
    #[test]
    fn every_override_reaches_the_knob_it_names() {
        let d = AudioConfig::default();
        let cases = [
            ("sample_rate = 48000", AudioConfig { sample_rate: 48000, ..d }),
            ("mic_chunk_samples = 1024", AudioConfig { mic_chunk_samples: 1024, ..d }),
            ("min_audio_samples = 4800", AudioConfig { min_audio_samples: 4800, ..d }),
            ("preroll_frames = 10", AudioConfig { preroll_frames: 10, ..d }),
            ("vad_silence_ms = 2300", AudioConfig { vad_silence_ms: 2300, ..d }),
            ("vad_min_speech_ms = 500", AudioConfig { vad_min_speech_ms: 500, ..d }),
            ("vad_speech_threshold = 0.7", AudioConfig { vad_speech_threshold: 0.7, ..d }),
        ];
        for (key, want) in cases {
            let cfg: ServerConfig = ServerConfig::figment(Toml::string(&format!("[audio]\n{key}")))
                .extract()
                .unwrap_or_else(|e| panic!("{key}: {e}"));
            assert_eq!(cfg.audio, want, "{key}");
        }
    }

    #[test]
    fn an_empty_device_means_the_system_default() {
        assert!(ServerConfig::default().initial_device().is_none());
        assert!(ServerConfig { device: "  ".into(), ..Default::default() }.initial_device().is_none());
        assert_eq!(
            ServerConfig { device: "Headset".into(), ..Default::default() }.initial_device(),
            Some("Headset".into()),
        );
    }

    /// This module's identity resolves to this module. With no worker script, the config
    /// file is the marker, so the file the server reads must sit where the probe lands.
    /// The probe itself is tested in `server_core`.
    #[test]
    fn this_modules_identity_resolves_to_this_module() {
        let root = server_core::module_root(&SERVER_ID).expect("the audio module is findable");
        assert!(root.join(SERVER_ID.config_name()).is_file(), "{}", root.display());
        assert!(root.is_absolute(), "{}", root.display());
    }

    /// The shipped TOML parses and overrides nothing under `[audio]`, so a fresh checkout
    /// runs the module's calibration. `vad_silence_ms` is in the file as a commented
    /// example, since a live value would ship one installation's preference to everyone.
    #[test]
    fn the_shipped_toml_parses_and_leaves_the_framing_to_the_module() {
        // Tests run with the crate root (`audio/rust`) as cwd, so ".." is the module.
        let toml = server_core::absolutize(Path::new("..")).join(SERVER_ID.config_name());
        assert!(toml.is_file(), "missing {}", toml.display());
        let cfg: ServerConfig = ServerConfig::figment(Toml::file(&toml))
            .extract()
            .expect("mic_server.toml must parse");
        assert_eq!(cfg.host, ServerConfig::default().host);
        assert_eq!(cfg.port, ServerConfig::default().port);

        assert_eq!(
            cfg.audio,
            AudioConfig::default(),
            "a value set in the TOML is a second place it can drift",
        );
    }
}
