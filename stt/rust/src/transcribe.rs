//! A WAV file on this machine, and what was said in it.
//!
//! `stt_mcp`'s `transcribe_file` tool and `onestt transcribe` both call
//! [`transcribe_file`] and differ only in how they print the answer. Nothing here holds a
//! model: the samples go to `stt_server` through [`SttClient`].

use crate::cli::{Fault, Transcript};
use crate::client::{SttClient, SttClientConfig};

/// Read a WAV file, send its samples to the server and return the words.
///
/// The file is read before the server is contacted, so a missing path or an unreadable
/// format fails at once and not after a cold server has loaded a model.
///
/// A recording with no speech is `Ok`, with [`Transcript::speech`] false and a note in
/// place of the words. A transcription that could not happen is `Err`:
/// [`Fault::no_server`] when the server could not be reached, [`Fault::failed`] after.
pub async fn transcribe_file(
    server: &SttClientConfig,
    requested: &str,
) -> Result<Transcript, Fault> {
    // Timed from the top: the caller's wait includes reading the file and starting a
    // server when there was none.
    let t0 = std::time::Instant::now();
    let requested = requested.trim();
    if requested.is_empty() {
        return Err(Fault::failed("no path — transcribe_file takes the path of a WAV file"));
    }
    // Absolute in every message: the caller may run in another directory.
    let path = server_core::absolutize(std::path::Path::new(requested));
    let (samples, rate) = crate::wav::read_pcm16_mono(&path).map_err(Fault::failed)?;
    if samples.is_empty() {
        return Err(Fault::failed(format!("{} holds no audio", path.display())));
    }
    let seconds = samples.len() as f64 / rate.max(1) as f64;
    tracing::info!("[transcribe_file] {} — {:.2}s @ {}Hz", path.display(), seconds, rate);

    let mut stt = SttClient::connect(server).await.map_err(Fault::no_server)?;
    // One turn per call, so the server's log tells concurrent callers apart: a turn is the
    // id a client mints for its requests.
    stt.set_turn(Some(server_core::new_turn_id()));
    // The file's rate, not the rate the server asks clients to capture at.
    let text = stt.transcribe(&samples, rate).await;
    // Best effort: a server that already went away has nothing to be told.
    let _ = stt.stop().await;
    let text = text.map_err(Fault::failed)?;

    match stt.last_hop {
        Some(h) => tracing::info!("[transcribe_file] {} chars in {:.1}s — {}ms in the server, \
                                   {}ms elsewhere",
                                  text.len(), t0.elapsed().as_secs_f64(), h.server_ms,
                                  h.transit_ms()),
        None => tracing::info!("[transcribe_file] {} chars in {:.1}s", text.len(),
                               t0.elapsed().as_secs_f64()),
    }
    // The note and `speech` come from one test, so they always agree.
    let speech = !text.trim().is_empty();
    Ok(Transcript {
        text: if speech { text } else { format!("(no speech in {seconds:.2}s of audio)") },
        path: path.display().to_string(),
        seconds,
        sample_rate: rate,
        speech,
        elapsed: t0.elapsed().as_secs_f64(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A bad path fails on the file before any server is contacted. Nothing listens and
    /// auto-start is off, so with the order reversed the error would be about the server.
    #[tokio::test]
    async fn a_bad_path_fails_before_the_server_is_touched() {
        let server = SttClientConfig {
            url: "ws://127.0.0.1:9/ws".into(),
            addr: "127.0.0.1:9".into(),
            exe: None,
            ..Default::default()
        };
        let missing = std::env::temp_dir().join("stt_no_such_recording.wav");
        let e = transcribe_file(&server, &missing.to_string_lossy()).await.unwrap_err();
        assert!(e.message.contains("stt_no_such_recording.wav"), "{e}");
        assert!(!e.message.contains("STT server"), "the file was never read: {e}");
        // The file's failure, code 1, and not the absent server's, code 3.
        assert_eq!(e.code, crate::cli::exit::FAILED, "{e}");

        // A blank path must not reach the filesystem as "".
        let blank = transcribe_file(&server, "   ").await.unwrap_err();
        assert!(blank.message.contains("transcribe_file takes the path"), "{blank}");
    }

    /// Whatever a caller passes, the messages name a path that means the same thing from
    /// any working directory.
    #[tokio::test]
    async fn a_relative_path_is_reported_absolute() {
        let server = SttClientConfig { exe: None, ..Default::default() };
        let cwd = std::env::current_dir().unwrap().display().to_string();
        let e = transcribe_file(&server, "no_such_dir/nothing.wav").await.unwrap_err();
        assert!(e.message.starts_with(&cwd), "the error must name an absolute path: {e}");
        assert!(e.message.contains("nothing.wav"), "{e}");
    }
}
