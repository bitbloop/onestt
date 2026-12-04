//! Drives the real VAD thread from a WAV file instead of a microphone, so onset, pre-roll
//! (the audio from before the onset, sent in front of the utterance) and end of speech can
//! be checked repeatably:
//!
//!   cargo run --example vad_from_wav --manifest-path audio/rust/Cargo.toml <file.wav>
//!
//! The samples go into the same kind of ring the cpal callback writes, and the events
//! come from the same [`audio_core::VadThread`]. Three seconds of silence are appended,
//! because a segment, the utterance or the last piece of a long one, ends only after
//! `vad_silence_ms` of quiet.
//!
//! Any 16-bit PCM WAV works, mono or stereo, at any rate: `mic::convert_to_mono_i16`
//! brings it to the configured rate through the filter a device that cannot deliver it
//! goes through.

use std::time::{Duration, Instant};

use audio_core::mic::{RING_SECONDS, convert_to_mono_i16};
use audio_core::{AudioConfig, VadEvent, VadThread};
use ringbuf::traits::{Producer, Split};

/// Minimal 16-bit PCM WAV reader: returns (samples, channels, sample_rate).
fn read_wav(path: &str) -> Result<(Vec<i16>, u16, u32), String> {
    let bytes = std::fs::read(path).map_err(|e| format!("{}: {}", path, e))?;
    if bytes.len() < 12 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err("not a RIFF/WAVE file".into());
    }
    let (mut channels, mut rate, mut bits) = (0u16, 0u32, 0u16);
    let mut pos = 12;
    while pos + 8 <= bytes.len() {
        let id = &bytes[pos..pos + 4];
        let size = u32::from_le_bytes([bytes[pos + 4], bytes[pos + 5], bytes[pos + 6], bytes[pos + 7]]) as usize;
        let body = pos + 8;
        if id == b"fmt " && body + 16 <= bytes.len() {
            channels = u16::from_le_bytes([bytes[body + 2], bytes[body + 3]]);
            rate = u32::from_le_bytes([bytes[body + 4], bytes[body + 5], bytes[body + 6], bytes[body + 7]]);
            bits = u16::from_le_bytes([bytes[body + 14], bytes[body + 15]]);
        } else if id == b"data" {
            if bits != 16 {
                return Err(format!("only 16-bit PCM is supported, got {} bits", bits));
            }
            let end = (body + size).min(bytes.len());
            let samples = bytes[body..end]
                .chunks_exact(2)
                .map(|c| i16::from_le_bytes([c[0], c[1]]))
                .collect();
            return Ok((samples, channels, rate));
        }
        pos = body + size + (size & 1);
    }
    Err("no data chunk".into())
}

fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("debug,ort=error")),
        )
        .with_target(false)
        .init();

    let path = match std::env::args().nth(1) {
        Some(p) => p,
        None => {
            eprintln!("usage: vad_from_wav <file.wav>");
            std::process::exit(2);
        }
    };

    let cfg = AudioConfig::default();
    let (raw, channels, rate) = match read_wav(&path) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("read failed: {}", e);
            std::process::exit(1);
        }
    };
    let speech = convert_to_mono_i16(
        &raw,
        channels as usize,
        channels > 1,
        rate != cfg.sample_rate,
        rate as f64,
        cfg.sample_rate as f64,
    );
    println!(
        "{}: {} ch, {}Hz, {} samples ({:.2}s) -> {} mono samples at {}Hz ({:.2}s)",
        path, channels, rate, raw.len(), raw.len() as f64 / rate as f64 / channels as f64,
        speech.len(), cfg.sample_rate, speech.len() as f64 / cfg.sample_rate as f64,
    );

    // The same ring the cpal callback writes into, at the same capacity.
    let rb = ringbuf::HeapRb::<i16>::new(RING_SECONDS * cfg.sample_rate as usize);
    let (mut prod, cons) = rb.split();
    let (thread, mut rx) = VadThread::start(cons, cfg);

    // Fed at real time, as a device would; faster would overrun the ring.
    let trailing_silence = cfg.sample_rate as usize * 3;
    let speech_len = speech.len();
    let feeder = std::thread::spawn(move || {
        let frame = cfg.mic_chunk_samples as usize;
        let mut fed = 0usize;
        let silence = vec![0i16; frame];
        let total = speech.len() + trailing_silence;
        while fed < total {
            let chunk: &[i16] = if fed < speech.len() {
                &speech[fed..(fed + frame).min(speech.len())]
            } else {
                &silence
            };
            let mut written = 0;
            while written < chunk.len() {
                written += prod.push_slice(&chunk[written..]);
                if written < chunk.len() {
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
            fed += chunk.len();
            std::thread::sleep(Duration::from_millis(cfg.ms_per_frame() as u64));
        }
    });

    let started = Instant::now();
    let deadline = Duration::from_secs_f64(
        (speech_len + trailing_silence) as f64 / cfg.sample_rate as f64 + 3.0,
    );
    let mut events: Vec<String> = Vec::new();
    while started.elapsed() < deadline {
        match rx.try_recv() {
            Ok(VadEvent::SpeechStart) => {
                println!("  [{:>5.1}s] SpeechStart", started.elapsed().as_secs_f32());
                events.push("SpeechStart".into());
            }
            Ok(VadEvent::SpeechEnd { samples }) => {
                println!(
                    "  [{:>5.1}s] SpeechEnd   {} samples ({:.2}s, {:.2}s of it pre-roll)",
                    started.elapsed().as_secs_f32(),
                    samples.len(),
                    samples.len() as f64 / cfg.sample_rate as f64,
                    cfg.preroll_ms() / 1000.0,
                );
                events.push("SpeechEnd".into());
            }
            Err(_) => std::thread::sleep(Duration::from_millis(10)),
        }
    }

    let _ = feeder.join();
    thread.stop();

    println!("\nevents: {:?}", events);
    let ok = events.first().map(|e| e == "SpeechStart").unwrap_or(false)
        && events.iter().any(|e| e == "SpeechEnd");
    println!("verdict: {}", if ok { "PASS — speech detected, SpeechStart before SpeechEnd" } else { "FAIL — expected a SpeechStart followed by a SpeechEnd" });
    if !ok {
        std::process::exit(1);
    }
}
