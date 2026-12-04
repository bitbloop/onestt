//! What `onestt` and `stt_mcp` both set up before reaching a server: the log and the two
//! servers' clients. Not a target of its own: a directory without `main.rs` is not a
//! binary.

use std::io::IsTerminal as _;

use audio_core::client::AudioClientConfig;
use stt_core::client::{SttClientConfig, client_config};
use stt_core::host::{Paths, ServerConfig, config_path};
use stt_core::listen::audio_client_config;
use stt_core::SERVER_ID;
use tracing::{info, warn};

/// The log on stderr, at `info` unless `RUST_LOG` says otherwise: stdout is the answer
/// (`onestt`) or the JSON-RPC stream (`stt_mcp`). Coloured only on a terminal, so a log a
/// launcher redirects to a file holds no escape sequences.
pub fn init_log() {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_ansi(std::io::stderr().is_terminal())
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();
}

/// Where `stt_server` is and how to start it, logging what was resolved.
///
/// Uses `Paths` and not `SttHost`, because a client never builds a worker.
pub fn stt(cfg: &ServerConfig) -> SttClientConfig {
    let paths = Paths::resolve(cfg);
    let server = client_config(cfg, &paths);
    info!("stt server {} | module {} | config {}",
          server.url, paths.module_dir.display(), config_path());
    if !paths.worker_script.is_file() {
        warn!("worker script not found: {} — set module_dir or {}, or a \
               server started from here will have nothing to run",
              paths.worker_script.display(), SERVER_ID.config_env());
    }
    if server.exe.is_none() {
        warn!("no stt_server binary beside this one — auto-start is off, so a transcription \
               will fail unless a server is already listening on {}", server.addr);
    }
    server
}

/// Where `mic_server` is and how to start it, logging what was resolved.
pub fn audio() -> AudioClientConfig {
    let id = &audio_core::SERVER_ID;
    let cfg = audio_core::host::ServerConfig::load().unwrap_or_default();
    let dir = server_core::module_dir_from_config(id);
    let exe = server_core::server_exe(
        id,
        &dir,
        std::env::var(id.exe_env()).ok(),
        std::env::current_exe().ok().as_deref(),
    );
    let audio = audio_client_config(&cfg, dir.clone(), exe);
    // The binary is the one value probed and not read from a config. An auto-start that
    // reaches the wrong build, or none, is otherwise visible only when a `listen` window
    // fails.
    info!("mic server {} | module {} | config {} | exe {}",
          audio.url, dir.display(), audio_core::host::config_path(),
          audio.exe.as_ref().map_or_else(|| "-".to_string(), |p| p.display().to_string()));
    if audio.exe.is_none() {
        let binary = id.binary();
        warn!("no {binary} binary beside this one or under the checkout holding {} — \
               auto-start is off, so `listen` will fail unless a server is already \
               listening on {}. Set {}, or build it with `cargo build \
               --release --features server --bin {binary}`",
              dir.display(), audio.addr, id.exe_env());
    }
    audio
}
