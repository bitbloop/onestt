//! PCM in, text out: the worker protocol and the one conversion that feeds it.
//!
//! [`SttWorker`] is the typed interface over `stt/python/worker_stt.py`: `WorkerRequest`
//! and `WorkerReply` are its whole protocol, so a caller cannot build a verb outside the
//! set and every answer carries one verdict, the `done` line that ends it. The `hello`
//! belongs to the layer below ([`worker_core::PythonWorker::hello`]), because the
//! handshake is the same whatever the worker does. The wire text is docs/protocol.md,
//! section Requests and replies.
//!
//! The socket carries int16 mono PCM and the pipe base64 float32 little-endian; the
//! conversion below turns the first into the second.

use std::time::Duration;

use base64::Engine as _;
use serde::{Deserialize, Serialize};
use worker_core::{ManagedWorker, WorkerError};

/// The divisor that maps int16 into [-1, 1): 32768, not 32767, matching
/// `np.int16 / 32768.0` on the Python side of every audio path in this tree.
const I16_SCALE: f32 = 32768.0;

/// How long the warmup's answer may take: the model load, and on a fresh machine the
/// downloads before it, which [`worker_core::DEFAULT_WORKER_READ_TIMEOUT`] kills midway.
/// The slowest path measured is `auto` downloading `medium.en`, `small.en` and `base` in
/// turn, 622.6 s, and 934 s is that and half again: docs/history.md, sections A first
/// model download is read under its own bound (2026-11-07) and The default model is
/// picked for the machine (2026-12-02).
const WARMUP_READ_TIMEOUT: Duration = Duration::from_secs(934);

/// What this host, the Rust side of the worker pipe, asks the worker to do: the whole verb
/// set, as one type, so a verb the worker does not serve cannot be built. `worker_stt.py`
/// registers exactly these two.
#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum WorkerRequest<'a> {
    /// Load the model and run it once. Answered with a verdict and nothing else.
    SttWarmup,
    /// `audio` is base64 float32 little-endian at `sample_rate`; the worker resamples.
    Transcribe { audio: &'a str, sample_rate: u32 },
}

/// What the worker answers with: the whole line set, as one type.
///
/// Every answer carries `ok`. Requiring it is safe because
/// [`worker_core::PythonWorker::hello`] refuses an older worker at spawn.
#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum WorkerReply {
    /// Anything the worker says before its verdict. `worker_proto.run_main_loop` writes
    /// one for a request it could not dispatch at all.
    Error { message: String },
    /// The last line of every answer: the verdict, and whatever the verb produced.
    Done {
        #[serde(default)]
        ok: bool,
        #[serde(default)]
        text: String,
        #[serde(default)]
        error: Option<String>,
    },
}

impl WorkerReply {
    /// The verdict of one answer: the text it produced, or the reason it failed. A line
    /// outside the protocol is a fault here, not a field that reads as absent downstream.
    fn verdict(lines: &[serde_json::Value]) -> Result<String, WorkerError> {
        // An `error` line, kept as the reason for a verdict that carries none: the loop's
        // own dispatch failures say why there and then write a bare `done`.
        let mut said: Option<String> = None;
        for line in lines {
            match serde_json::from_value::<WorkerReply>(line.clone()) {
                Ok(WorkerReply::Error { message }) => said = Some(message),
                Ok(WorkerReply::Done { ok, text, error }) => {
                    return if ok {
                        Ok(text)
                    } else {
                        Err(WorkerError::Protocol(error.or(said).unwrap_or_else(|| {
                            "the worker refused and said nothing about why".into()
                        })))
                    };
                }
                Err(e) => {
                    return Err(WorkerError::Protocol(format!(
                        "unreadable line from the worker: {e}"
                    )));
                }
            }
        }
        Err(WorkerError::Protocol(
            "the worker's answer carried no done line".into(),
        ))
    }
}

/// One request, from the typed verb to the typed verdict. [`ManagedWorker`] carries
/// `Value` lines it does not read, so the conversions live here. `None` reads under the
/// worker's own timeout.
async fn ask(
    managed: &mut ManagedWorker,
    req: WorkerRequest<'_>,
    read_timeout: Option<Duration>,
) -> Result<String, WorkerError> {
    let value = serde_json::to_value(&req).map_err(|e| WorkerError::Protocol(e.to_string()))?;
    let lines = match read_timeout {
        Some(t) => managed.request_within(&value, t).await?,
        None => managed.request(&value).await?,
    };
    WorkerReply::verdict(&lines)
}

/// Speech-to-text worker: one Python subprocess, faster-whisper on the CPU.
pub struct SttWorker {
    managed: ManagedWorker,
}

impl SttWorker {
    /// `envs` is the worker's whole environment; `crate::host::worker_envs` builds it in
    /// production, and nothing below derives a `PYTHONPATH` from a layout.
    pub fn new(python_exe: &str, script_path: &str, envs: Vec<(String, String)>) -> Self {
        Self {
            managed: ManagedWorker::new("stt", python_exe, script_path, envs),
        }
    }

    /// Spawn the process and read its `hello`. Async because the handshake is a read:
    /// see [`worker_core::ManagedWorker::start`].
    pub async fn start(&mut self) -> Result<(), WorkerError> {
        self.managed.start().await
    }

    /// Transcribe base64-encoded f32 PCM to text.
    ///
    /// **An empty string is a valid answer; a worker with no model is not.** The verdict
    /// keeps them apart: a worker whose transcriber was never built answers `ok: false`.
    /// [`ManagedWorker`] retries a request on a respawned worker, which loads its model
    /// inside that retry, so the retry too answers with text or an error.
    pub async fn transcribe(
        &mut self,
        audio_b64: &str,
        sample_rate: u32,
    ) -> Result<String, WorkerError> {
        ask(
            &mut self.managed,
            WorkerRequest::Transcribe { audio: audio_b64, sample_rate },
            None,
        )
        .await
    }

    /// Load the model and run it once, so the first real utterance does not pay for it,
    /// and a broken configuration (the transcriber's placement check) shows here.
    ///
    /// The one answer read under `WARMUP_READ_TIMEOUT`. A transcription stays on the
    /// generic bound, which is what catches a wedged worker.
    pub async fn warmup(&mut self) -> Result<(), WorkerError> {
        ask(&mut self.managed, WorkerRequest::SttWarmup, Some(WARMUP_READ_TIMEOUT))
            .await
            .map(|_| ())
    }

    pub async fn shutdown(&mut self) {
        self.managed.shutdown().await;
    }

    pub fn is_running(&mut self) -> bool {
        self.managed.is_running()
    }
}

// ───────────────────────────── PCM in ─────────────────────────────

/// int16 little-endian bytes -> samples. A trailing odd byte is dropped: half a sample is
/// the sender's framing error and carries nothing usable.
pub fn decode_i16_le(bytes: &[u8]) -> Vec<i16> {
    bytes
        .chunks_exact(2)
        .map(|b| i16::from_le_bytes([b[0], b[1]]))
        .collect()
}

/// Samples -> the int16 little-endian bytes the socket carries. The inverse of
/// [`decode_i16_le`], so a client never spells out the byte order itself.
pub fn encode_i16_le(samples: &[i16]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(samples.len() * 2);
    for &s in samples {
        bytes.extend_from_slice(&s.to_le_bytes());
    }
    bytes
}

/// Samples -> what the worker protocol carries: base64 float32 little-endian.
///
/// Little-endian explicitly, not a native-endian cast of the slice: the Python side reads
/// the buffer as `np.float32`, and its byte order is part of the protocol.
fn samples_to_f32_b64(samples: &[i16]) -> String {
    let mut bytes = Vec::with_capacity(samples.len() * 4);
    for &s in samples {
        bytes.extend_from_slice(&(s as f32 / I16_SCALE).to_le_bytes());
    }
    base64::engine::general_purpose::STANDARD.encode(&bytes)
}

/// One transcription, from the bytes a client sent to the text it is waiting for.
///
/// An empty frame, a binary frame holding no whole sample, is answered as silence without
/// waking the model.
pub async fn transcribe_pcm(
    worker: &mut SttWorker,
    pcm: &[u8],
    sample_rate: u32,
) -> Result<String, WorkerError> {
    let samples = decode_i16_le(pcm);
    if samples.is_empty() {
        return Ok(String::new());
    }
    let b64 = samples_to_f32_b64(&samples);
    worker.transcribe(&b64, sample_rate).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// The request as the Python handler reads it. Its keys are these field names, so a
    /// rename shows up here.
    #[test]
    fn a_request_is_the_line_the_python_worker_reads() {
        assert_eq!(
            serde_json::to_value(WorkerRequest::SttWarmup).unwrap(),
            json!({"type": "stt_warmup"})
        );
        assert_eq!(
            serde_json::to_value(WorkerRequest::Transcribe { audio: "AAA=", sample_rate: 16000 })
                .unwrap(),
            json!({"type": "transcribe", "audio": "AAA=", "sample_rate": 16000})
        );
    }

    #[test]
    fn a_verdict_of_ok_is_the_text_it_carried() {
        let lines = [json!({"type": "done", "ok": true, "text": "what was said"})];
        assert_eq!(WorkerReply::verdict(&lines).unwrap(), "what was said");
    }

    /// Silence, the reason this pipe needs a verdict: an empty transcript from a working
    /// model is not a failure.
    #[test]
    fn an_empty_transcript_with_a_good_verdict_is_silence_not_a_failure() {
        let lines = [json!({"type": "done", "ok": true, "text": ""})];
        assert_eq!(WorkerReply::verdict(&lines).unwrap(), "");
    }

    /// The same empty text with a failed verdict is an error carrying the worker's own
    /// words.
    #[test]
    fn a_failed_verdict_is_the_reason_the_worker_gave() {
        let lines = [json!({"type": "done", "ok": false, "text": "", "error": "STT not available"})];
        let err = WorkerReply::verdict(&lines).unwrap_err();
        assert!(matches!(err, WorkerError::Protocol(_)), "{err:?}");
        assert_eq!(err.to_string(), "worker protocol error: STT not available");
    }

    /// A dispatch the loop refused: it says why on an `error` line and ends with a bare
    /// `done`, so the reason is one line further back. The verdict still carries it.
    #[test]
    fn a_reason_written_before_the_done_line_is_still_the_reason() {
        let lines = [
            json!({"type": "error", "message": "Unknown type: speak"}),
            json!({"type": "done"}),
        ];
        let err = WorkerReply::verdict(&lines).unwrap_err();
        assert!(err.to_string().contains("Unknown type: speak"), "{err}");
    }

    /// A refusal with no reason anywhere says so, and does not pass an empty string on as
    /// the answer.
    #[test]
    fn a_refusal_with_no_reason_anywhere_says_so() {
        let lines = [json!({"type": "done", "ok": false})];
        let err = WorkerReply::verdict(&lines).unwrap_err();
        assert!(err.to_string().contains("said nothing about why"), "{err}");
    }

    /// A line this protocol does not have is a fault at the pipe, not a field that reads
    /// as absent.
    #[test]
    fn a_line_that_is_not_part_of_this_protocol_is_refused() {
        let lines = [json!({"type": "chunk", "pcm_b64": "AAA="})];
        let err = WorkerReply::verdict(&lines).unwrap_err();
        assert!(err.to_string().contains("unreadable line"), "{err}");
    }

    /// The two Python files that spell the protocol version by hand, held to the host's.
    /// Neither can import `worker_proto` for it: the mock imports only the standard
    /// library, and the example is a host, whose `sys.stdout` the import would rebind.
    #[test]
    fn the_mock_worker_announces_the_protocol_this_host_accepts() {
        let module = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        for (path, marker) in [
            (module.join("rust/tests/mock_worker_stt.py"), "\"protocol\":"),
            (module.join("examples/transcribe_file.py"), "PROTOCOL ="),
        ] {
            let src = std::fs::read_to_string(&path)
                .unwrap_or_else(|e| panic!("{}: {e}", path.display()));
            let at = src
                .find(marker)
                .unwrap_or_else(|| panic!("no `{marker}` in {}", path.display()))
                + marker.len();
            let stated: u32 = src[at..]
                .trim_start()
                .split(|c: char| !c.is_ascii_digit())
                .next()
                .and_then(|d| d.parse().ok())
                .unwrap_or_else(|| panic!("no number after `{marker}` in {}", path.display()));
            assert_eq!(stated, worker_core::PROTOCOL, "{} is stale", path.display());
        }
    }

    fn decode_b64_f32(b64: &str) -> Vec<f32> {
        let bytes = base64::engine::general_purpose::STANDARD.decode(b64).unwrap();
        bytes
            .chunks_exact(4)
            .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
            .collect()
    }

    #[test]
    fn samples_cross_the_pipe_as_little_endian_float32() {
        let samples = [0i16, 32767, -32768, 16384];
        let f = decode_b64_f32(&samples_to_f32_b64(&samples));
        assert_eq!(f.len(), samples.len());
        assert_eq!(f[0], 0.0);
        assert!((f[1] - 0.999_969_5).abs() < 1e-6, "{}", f[1]);
        assert_eq!(f[2], -1.0);
        assert_eq!(f[3], 0.5);
    }

    /// The wire is int16 LE and the pipe is f32 LE, and this is the whole conversion
    /// between them: a byte-order mistake in it is silence or noise.
    #[test]
    fn wire_bytes_round_trip_through_the_conversion() {
        let pcm: Vec<u8> = [0i16, 16384, -16384]
            .iter()
            .flat_map(|s| s.to_le_bytes())
            .collect();
        assert_eq!(decode_i16_le(&pcm), vec![0, 16384, -16384]);
        let f = decode_b64_f32(&samples_to_f32_b64(&decode_i16_le(&pcm)));
        assert_eq!(f, vec![0.0, 0.5, -0.5]);
    }

    /// The client encodes what the server decodes, tested as a round trip because what
    /// matters is that the two halves agree.
    #[test]
    fn the_wire_encoding_is_the_exact_inverse_of_the_wire_decoding() {
        let samples = [0i16, 32767, -32768, 16384, -1];
        assert_eq!(decode_i16_le(&encode_i16_le(&samples)), samples);
        assert_eq!(encode_i16_le(&[16384]), vec![0x00, 0x40]);
        assert!(encode_i16_le(&[]).is_empty());
    }

    #[test]
    fn a_half_sample_at_the_end_is_dropped_not_mangled() {
        let pcm = [0x00, 0x40, 0x7f]; // one whole sample plus a stray byte
        assert_eq!(decode_i16_le(&pcm), vec![16384]);
    }

    #[test]
    fn an_empty_frame_carries_no_samples() {
        assert!(decode_i16_le(&[]).is_empty());
        assert_eq!(samples_to_f32_b64(&[]), "");
    }

    /// Silence costs no worker round trip. Tested with no worker at all: reaching one
    /// from here would panic on the `None` inside.
    #[tokio::test]
    async fn an_empty_frame_is_answered_without_a_worker_call() {
        let mut w = SttWorker::new("python-that-does-not-exist", "no-such-script.py", Vec::new());
        assert_eq!(transcribe_pcm(&mut w, &[], 16000).await.unwrap(), "");
    }
}
