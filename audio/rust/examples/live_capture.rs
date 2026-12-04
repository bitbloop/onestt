//! Opens the real microphone and prints what the VAD hears, then swaps to a device by
//! name and listens again. An example rather than a test, because it takes the
//! microphone.
//!
//!   cargo run --example live_capture --manifest-path audio/rust/Cargo.toml [seconds]
//!
//! Speak during the window, the seconds it listens to a device for: each utterance
//! prints a `SpeechStart` and then a `SpeechEnd` whose duration includes the pre-roll, the
//! audio from before the VAD's onset that is sent in front of the utterance.

use std::time::{Duration, Instant};

use audio_core::{AudioCapture, AudioConfig, VadEvent, list_input_devices};

fn drain(rx: &mut tokio::sync::mpsc::Receiver<VadEvent>, cfg: &AudioConfig, window: Duration) {
    let started = Instant::now();
    let mut starts = 0;
    let mut ends = 0;
    while started.elapsed() < window {
        match rx.try_recv() {
            Ok(VadEvent::SpeechStart) => {
                starts += 1;
                println!("  [{:>5.1}s] SpeechStart", started.elapsed().as_secs_f32());
            }
            Ok(VadEvent::SpeechEnd { samples }) => {
                ends += 1;
                println!(
                    "  [{:>5.1}s] SpeechEnd   {} samples ({:.2}s)",
                    started.elapsed().as_secs_f32(),
                    samples.len(),
                    samples.len() as f64 / cfg.sample_rate as f64,
                );
            }
            Err(_) => std::thread::sleep(Duration::from_millis(20)),
        }
    }
    println!("  window closed: {} SpeechStart, {} SpeechEnd", starts, ends);
}

fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("debug,ort=error")),
        )
        .with_target(false)
        .init();

    let seconds: u64 = std::env::args().nth(1).and_then(|s| s.parse().ok()).unwrap_or(6);
    let cfg = AudioConfig::default();

    println!("Input devices:");
    let devices = list_input_devices();
    for (name, is_default) in &devices {
        println!("  {} {}", if *is_default { "*" } else { " " }, name);
    }
    if devices.is_empty() {
        println!("  (none — nothing to probe)");
        return;
    }

    println!(
        "\nConfig: {}Hz, {} samples/frame ({}ms), pre-roll {} frames ({:.0}ms), \
         silence {}ms ({}f), min speech {}ms ({}f), threshold {:.2}",
        cfg.sample_rate, cfg.mic_chunk_samples, cfg.ms_per_frame(),
        cfg.preroll_frames, cfg.preroll_ms(),
        cfg.vad_silence_ms, cfg.silence_frames_needed(),
        cfg.vad_min_speech_ms, cfg.min_speech_frames(),
        cfg.vad_speech_threshold,
    );

    let mut capture = AudioCapture::new(cfg);

    println!("\n-- default device, {}s --", seconds);
    let mut rx = match capture.start(None) {
        Ok(rx) => rx,
        Err(e) => {
            println!("  failed to open the default device: {}", e);
            return;
        }
    };
    println!("  active={} device={:?}", capture.is_active(), capture.current_device());
    drain(&mut rx, &cfg, Duration::from_secs(seconds));

    // Swap to a device by name, the path a settings panel's device switch takes.
    let named = devices[0].0.clone();
    println!("\n-- hot swap to \"{}\", {}s --", named, seconds.min(3));
    let mut rx = match capture.start(Some(&named)) {
        Ok(rx) => rx,
        Err(e) => {
            println!("  failed to open \"{}\": {}", named, e);
            return;
        }
    };
    println!("  active={} device={:?}", capture.is_active(), capture.current_device());
    drain(&mut rx, &cfg, Duration::from_secs(seconds.min(3)));

    capture.stop();
    println!("\nstopped: active={} device={:?}", capture.is_active(), capture.current_device());
}
