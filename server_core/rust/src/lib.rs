//! `server_core`: how a module's server is named, found, started and stopped, with no
//! domain in it.
//!
//! Every module ships the same shape: a singleton server owning a scarce thing (a model,
//! the microphone), a TOML beside it, a client that starts the server when none is
//! listening, and a bounded shutdown. This crate holds that shape and nothing of what a
//! server does.
//!
//! A peer of the domain crates: nothing here depends on `stt_core`, `audio_core` or any
//! consumer, and a domain crate starts a server through this crate, never through another
//! domain crate. Calling another module's server through that module's client is allowed:
//! `stt_core`'s `listen` uses `audio_core`'s.
//!
//! One [`ServerId`] per module states what differs, and every name derives from it.
//! [`timing`] is here because nothing in it is speech: one spoken turn, whose id a client
//! mints for its requests and a server writes into its log and onto its reply, crosses
//! several processes, and of the two protocols only the STT socket carries its fields,
//! `mic_server` stamping nothing; [`spawn`] because on Windows every child would otherwise
//! open a console window.

pub mod bootstrap;
pub mod lifecycle;
pub mod module;
pub mod spawn;
pub mod timing;

pub use bootstrap::{Bootstrap, default_state_dir, ensure_started, is_listening};
pub use lifecycle::{SHUTDOWN_GRACE_S, SessionStop, Sessions, close_sessions, shutdown_signal};
pub use spawn::{hide_console, hide_console_std};
pub use timing::{Handling, Hop, new_turn_id, now_ms};
pub use module::{
    absolutize, config_path, cwd, module_dir_from_config, module_root, server_exe,
};

/// One module's server identity. Every name a person or a path uses derives from these
/// six fields, so a log file or an env var cannot disagree with its server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ServerId {
    /// The module directory, which [`module::candidates`] joins under each ancestor of the
    /// executable: `stt`, `audio`.
    pub module: &'static str,
    /// The server's own word and the stem of every derived name: `stt`, `mic`. Separate
    /// from [`Self::module`] because a server need not be named after its directory.
    pub name: &'static str,
    /// How the server reads in a sentence: "no STT server", "no mic server". Separate
    /// from [`Self::name`] because capitalisation cannot be derived from it.
    pub label: &'static str,
    /// A file, relative to the module root, that proves a directory is that root: the
    /// worker script the server spawns. `None` for a module with no Python half, whose
    /// config file is then the marker.
    pub marker: Option<&'static str>,
    /// The default bind interface. Loopback for every server here: each arbitrates
    /// something that exists once on this machine, so a remote client has no use for it.
    pub host: &'static str,
    /// The default port, stated once per module so the server's bind address and the
    /// client's dial address cannot differ.
    pub port: u16,
}

impl ServerId {
    /// `stt_server` — the binary, and what an error tells somebody to build.
    pub fn binary(&self) -> String {
        format!("{}_server", self.name)
    }

    /// `stt_server.exe` on Windows, `stt_server` elsewhere.
    pub fn binary_file(&self) -> String {
        format!("{}{}", self.binary(), std::env::consts::EXE_SUFFIX)
    }

    /// `stt_server.toml`, relative to the module root.
    pub fn config_name(&self) -> String {
        format!("{}_server.toml", self.name)
    }

    /// `STT_SERVER_CONFIG` — names the config file outright, wherever it is.
    pub fn config_env(&self) -> String {
        format!("{}_SERVER_CONFIG", self.name.to_uppercase())
    }

    /// `STT_SERVER__` — the prefix of the variables that override a key of the config
    /// file, `__` separating the levels of a key: `STT_SERVER__STT__MODEL`.
    pub fn env_prefix(&self) -> String {
        format!("{}_SERVER__", self.name.to_uppercase())
    }

    /// `MIC_SERVER_EXE` — names the server binary a client may start.
    pub fn exe_env(&self) -> String {
        format!("{}_SERVER_EXE", self.name.to_uppercase())
    }

    /// `STT_SERVER_CONFIG`, `STT_SERVER__HOST` and `STT_SERVER__PORT` — what a client
    /// starts a server with, so the server reads the file the client read and listens
    /// where the client looks.
    pub fn start_envs(&self, host: &str, port: u16) -> Vec<(String, String)> {
        let prefix = self.env_prefix();
        vec![
            (self.config_env(), config_path(self)),
            (format!("{prefix}HOST"), host.to_string()),
            (format!("{prefix}PORT"), port.to_string()),
        ]
    }

    /// `STT_STATE_DIR` — moves `start.lock` and the spawned server's log.
    pub fn state_dir_env(&self) -> String {
        format!("{}_STATE_DIR", self.name.to_uppercase())
    }

    /// `stt_core` — the per-user directory those two live in by default.
    pub fn state_dir_name(&self) -> String {
        format!("{}_core", self.name)
    }

    /// `stt_server.log` — where a spawned server's stdout and stderr go.
    pub fn log_name(&self) -> String {
        format!("{}.log", self.binary())
    }

    /// `127.0.0.1:8771` — what the server binds and what a client probes.
    pub fn addr(&self) -> String {
        addr(self.host, self.port)
    }

    /// `ws://127.0.0.1:8771/ws` — the default endpoint.
    pub fn ws_url(&self) -> String {
        ws_url(&self.addr())
    }
}

/// `host:port`, for a host and port read from a config rather than compiled in.
pub fn addr(host: &str, port: u16) -> String {
    format!("{host}:{port}")
}

/// The WebSocket endpoint for an address. Every server here serves `/ws`, so a client
/// that overrides the address keeps the path.
pub fn ws_url(addr: &str) -> String {
    format!("ws://{addr}/ws")
}

/// The two identities as the modules declare them, and the checkout they live in, for
/// the tests of every module of this crate.
#[cfg(test)]
pub(crate) mod fixtures {
    use std::path::{Path, PathBuf};

    use super::ServerId;

    pub const STT: ServerId = ServerId {
        module: "stt",
        name: "stt",
        label: "STT",
        marker: Some("python/worker_stt.py"),
        host: "127.0.0.1",
        port: 8771,
    };
    pub const MIC: ServerId = ServerId {
        module: "audio", name: "mic", label: "mic", marker: None, host: "127.0.0.1", port: 41772,
    };

    /// The repository root. Tests run with this crate's root (`server_core/rust`) as the
    /// working directory, so the repository is its grandparent.
    pub fn repo_root() -> PathBuf {
        let parent = crate::module::absolutize(Path::new(".."));
        let repo = parent.parent().expect("the crate has a grandparent").to_path_buf();
        assert!(repo.join("Cargo.toml").is_file(), "no workspace manifest in {}", repo.display());
        repo
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixtures::{MIC, STT};

    /// Every name a server needs comes from one word, so the log file a client points at
    /// is the one the server writes. The audio module's server is `mic`, and no name of it
    /// comes from the directory.
    #[test]
    fn every_name_is_derived_from_the_server_name() {
        assert_eq!(STT.binary(), "stt_server");
        assert_eq!(STT.config_name(), "stt_server.toml");
        assert_eq!(STT.config_env(), "STT_SERVER_CONFIG");
        assert_eq!(STT.env_prefix(), "STT_SERVER__");
        assert_eq!(MIC.exe_env(), "MIC_SERVER_EXE");
        assert_eq!(STT.state_dir_env(), "STT_STATE_DIR");
        assert_eq!(STT.state_dir_name(), "stt_core");
        assert_eq!(STT.log_name(), "stt_server.log");
        assert!(STT.binary_file().starts_with("stt_server"));
        assert_eq!(STT.addr(), "127.0.0.1:8771");
        assert_eq!(addr("10.0.0.4", 9999), "10.0.0.4:9999");
        assert_eq!(STT.ws_url(), "ws://127.0.0.1:8771/ws");

        assert_eq!(MIC.binary(), "mic_server");
        assert_eq!(MIC.config_name(), "mic_server.toml");
        assert_eq!(MIC.env_prefix(), "MIC_SERVER__");
        assert_eq!(MIC.state_dir_env(), "MIC_STATE_DIR");
        assert_eq!(MIC.state_dir_name(), "mic_core");
        assert_eq!(MIC.log_name(), "mic_server.log");

        let envs = STT.start_envs("10.0.0.4", 9999);
        let names: Vec<&str> = envs.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(names, ["STT_SERVER_CONFIG", "STT_SERVER__HOST", "STT_SERVER__PORT"]);
        assert_eq!(envs[0].1, config_path(&STT), "the file this process resolved");
        assert_eq!((envs[1].1.as_str(), envs[2].1.as_str()), ("10.0.0.4", "9999"));
    }

    /// The endpoint path belongs to the crate, so an overridden address keeps `/ws`.
    #[test]
    fn the_endpoint_path_is_spelled_once() {
        assert_eq!(ws_url("10.0.0.4:9999"), "ws://10.0.0.4:9999/ws");
        assert_eq!(ws_url(&STT.addr()), STT.ws_url());
    }

    /// The label is not the name in capitals: `mic` reads as "no mic server is running",
    /// and `MIC` would not.
    #[test]
    fn the_label_is_english_not_a_transformation_of_the_name() {
        assert_eq!(MIC.label, "mic");
        assert_ne!(MIC.label, MIC.name.to_uppercase());
        assert_eq!(MIC.config_env(), "MIC_SERVER_CONFIG");
    }
}
