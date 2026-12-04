//! `stt_mcp`: the module as an MCP server over stdio.
//!
//! A client of `stt_server` and `mic_server`, like `onestt`: it holds no model and no
//! device (`docs/history.md`, section Two singletons, and why the servers are the shape
//! they are). `stt/README.md`, section MCP server, has the two tools, the registration
//! and what it resolves; `listen`'s bounds are the module doc of `stt_core::listen`.
//!
//! - stdout is the JSON-RPC stream. The log goes to stderr, and a server this process
//!   starts has its stdout and stderr sent to a file by `server_core::ensure_started`.
//! - `initialize` reaches no server, so it answers inside the client's `MCP_TIMEOUT`;
//!   the first tool call pays any model load.
//! - A failure the model can act on (a missing file, a stereo file, a server that will
//!   not start) is a result with `isError: true`, which is why the tool methods return a
//!   bare [`CallToolResult`]. Protocol errors are rmcp's.

use audio_core::client::AudioClientConfig;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{CallToolResult, ContentBlock};
use rmcp::{ServerHandler, ServiceExt, tool, tool_handler, tool_router};
use schemars::JsonSchema;
use tracing::{info, warn};

use server_core::shutdown_signal;
use stt_core::client::SttClientConfig;
use stt_core::host::ServerConfig;
use stt_core::listen::listen_window;
use stt_core::transcribe::transcribe_file;

mod common;

#[derive(Debug, serde::Deserialize, JsonSchema)]
struct TranscribeFileParams {
    /// Path to a 16-bit mono WAV file on the machine running this server. Relative paths
    /// resolve against the server's working directory, which is the client's — pass an
    /// absolute path to be sure.
    path: String,
}

#[derive(Debug, serde::Deserialize, JsonSchema)]
struct ListenParams {
    /// How long to listen for, in seconds. Omitted = 10. Clamped to 1..=30 by the
    /// server: a longer window cannot be requested.
    #[serde(default)]
    seconds: Option<f64>,
}

#[derive(Clone)]
struct SttMcp {
    /// Where `stt_server` is, and how to start it.
    server: SttClientConfig,
    /// Where `mic_server` is, and how to start it.
    audio: AudioClientConfig,
}

#[tool_router]
impl SttMcp {
    /// Read a WAV, ask the server what is in it, return the words.
    #[tool(
        description = "Transcribe a WAV file on the machine running this server with the \
                       local Whisper model, and return what was said as text. The file \
                       must be 16-bit mono PCM; its own header states the sample rate. \
                       Only text comes back — no audio is returned inline and nothing is \
                       written to disk. A recording with no speech in it returns a note \
                       saying so, which is an answer and not an error. Transcription runs \
                       on the CPU in one shared server process: the first call may have to \
                       start it and load the model, from seconds to over half a minute, \
                       or minutes on a first download, which a call gives up on after \
                       120 seconds. Later calls are warm."
    )]
    async fn transcribe_file(&self, Parameters(p): Parameters<TranscribeFileParams>) -> CallToolResult {
        match transcribe_file(&self.server, &p.path).await {
            // A tool result carries the sentence; the exit code is the command line's.
            Err(e) => CallToolResult::error(vec![ContentBlock::text(e.message)]),
            Ok(t) => CallToolResult::success(vec![ContentBlock::text(t.text)]),
        }
    }

    /// Open a bounded window on the room and report what was said in it.
    #[tool(
        description = "Listen to this machine's microphone for a few seconds and return \
                       what was said, as text. THIS RECORDS THE ROOM: it attaches to the \
                       shared mic server, which holds the microphone open while the \
                       window lasts and closes it again when the last listener detaches. \
                       The window is capped at 30 seconds by the server and cannot be \
                       extended by the caller (`seconds` defaults to 10 and is clamped); \
                       to hear more, call again — each window is a separate, visible \
                       call. No audio is written to disk and none is returned: only the \
                       transcript. A voice assistant on this machine that subscribes to \
                       the same mic server shares the microphone and is unaffected. A \
                       window nobody spoke in returns a note saying so, which is an \
                       answer and not an error. A window that closes while somebody is \
                       still speaking returns that sentence's words up to the close as \
                       its last line, where the mic server gives them, then a note \
                       saying speech was still underway."
    )]
    async fn listen(&self, Parameters(p): Parameters<ListenParams>) -> CallToolResult {
        match listen_window(&self.server, &self.audio, p.seconds).await {
            Err(e) => CallToolResult::error(vec![ContentBlock::text(e.message)]),
            // The words alone. A clamped window is reported in the log, and the other
            // facts of a window are in `onestt --json`.
            Ok(h) => CallToolResult::success(vec![ContentBlock::text(h.text)]),
        }
    }
}

#[tool_handler(
    name = "stt",
    instructions = "Local speech-to-text (Whisper on the CPU). transcribe_file reads a WAV \
                    file from this machine and returns what was said; listen opens a \
                    bounded window on this machine's microphone (10s by default, 30s at \
                    most) and returns what was said into it. Text only — no audio is ever \
                    returned inline and nothing is written to disk. listen records the \
                    room, so use it when the user asked to be listened to, not to check \
                    on a room. One server process holds the model and serves every \
                    session, so the first call may start it and load the model (seconds \
                    to over half a minute, minutes on a first download) and the rest are \
                    warm; a second server owns the microphone and opens the device only \
                    while somebody is subscribed."
)]
impl ServerHandler for SttMcp {}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    common::init_log();

    let cfg = ServerConfig::load()?;
    let server = common::stt(&cfg);

    // Resolved at startup, so a `listen` that cannot work shows in the log before it is
    // called. This reads a config and opens no device.
    let audio = common::audio();

    let service = SttMcp { server, audio }.serve(rmcp::transport::stdio()).await?;

    // `waiting()` returns when the client closes stdin. The signal arm, for Ctrl-C,
    // SIGTERM or Ctrl-Break, consumes the service and so drops it instead of closing it.
    tokio::select! {
        quit = service.waiting() => match quit {
            Ok(reason) => info!("[Shutdown] client closed the connection ({:?})", reason),
            Err(e) => warn!("[Shutdown] service ended with an error: {}", e),
        },
        _ = shutdown_signal() => info!("[Shutdown] stop signal"),
    }
    // Nothing to stop: this process owns no worker, and a subscription lives inside one
    // `listen` call. Killed mid-window, its socket closes and `mic_server` detaches it
    // like any client that disconnects.
    info!("[Shutdown] done");
    // Exit rather than return: on the signal path `tokio::io::stdin()` is still parked in
    // a blocking read, and dropping the runtime would wait for it.
    std::process::exit(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `transcribe_file` requires `path`, so a request without one never reaches the
    /// handler as an empty string.
    #[test]
    fn the_path_is_required_on_the_wire() {
        let p: TranscribeFileParams =
            serde_json::from_value(serde_json::json!({"path": "speech.wav"})).unwrap();
        assert_eq!(p.path, "speech.wav");

        assert!(serde_json::from_value::<TranscribeFileParams>(serde_json::json!({})).is_err(),
                "there is nothing to transcribe without a file");
        // An unknown field is ignored; a client sending extras still gets its transcript.
        assert!(serde_json::from_value::<TranscribeFileParams>(
            serde_json::json!({"path": "a.wav", "language": "de"})
        ).is_ok());
    }

    /// `listen` takes an optional `seconds` and nothing else.
    #[test]
    fn listen_takes_an_optional_window_and_nothing_else() {
        let p: ListenParams = serde_json::from_value(serde_json::json!({"seconds": 5})).unwrap();
        assert_eq!(p.seconds, Some(5.0));
        let bare: ListenParams = serde_json::from_value(serde_json::json!({})).unwrap();
        assert_eq!(bare.seconds, None);
        // An unknown field is ignored; a `seconds` that is not a number is refused.
        assert!(serde_json::from_value::<ListenParams>(
            serde_json::json!({"seconds": 5, "device": "Headset"})).is_ok());
        assert!(serde_json::from_value::<ListenParams>(
            serde_json::json!({"seconds": "five"})).is_err());
    }
}
