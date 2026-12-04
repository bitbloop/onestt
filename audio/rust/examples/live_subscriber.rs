//! Subscribe to the microphone the way an application does, and print what arrives.
//!
//! ```text
//! cargo run --no-default-features --features client --example live_subscriber -- [seconds]
//! ```
//!
//! It links no cpal and opens no device: it attaches to `mic_server`, which owns the
//! microphone. Two of these at once print the same segments, each an utterance or a piece
//! of a long one, from one open device.
//!
//! It also shows the reconnect path: kill `mic_server` while it runs and it says so,
//! starts a new server if it is allowed to, re-attaches, and the next utterance arrives
//! on the same receiver.
//!
//! `AUDIO_ADDR` points it elsewhere; `MIC_SERVER_EXE` names a binary it may start
//! (unset, it starts nothing and says what to run).

use std::path::PathBuf;
use std::time::{Duration, Instant};

use audio_core::client::{AudioClientConfig, AudioSubscription};
use audio_core::{SERVER_ID, VadEvent};

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info".into()),
        )
        .init();

    let seconds: u64 = std::env::args()
        .nth(1)
        .and_then(|a| a.parse().ok())
        .unwrap_or(20);
    let addr = std::env::var("AUDIO_ADDR").unwrap_or_else(|_| SERVER_ID.addr());
    let cfg = AudioClientConfig {
        url: server_core::ws_url(&addr),
        addr: addr.clone(),
        exe: std::env::var(SERVER_ID.exe_env()).ok().map(PathBuf::from),
        ..Default::default()
    };

    let (sub, mut events) = match AudioSubscription::subscribe(&cfg, None).await {
        Ok(pair) => pair,
        Err(e) => {
            eprintln!("cannot attach: {e}");
            std::process::exit(1);
        }
    };

    let f = sub.framing().get();
    // The pre-roll is the audio from before the VAD's onset, sent in front of each
    // utterance.
    println!(
        "attached to {addr}: {}Hz, {} samples/frame ({}ms), pre-roll {}f ({:.0}ms), \
         silence {}ms, min speech {}ms, floor {} samples",
        f.sample_rate, f.mic_chunk_samples, f.ms_per_frame(), f.preroll_frames,
        f.preroll_ms(), f.vad_silence_ms, f.vad_min_speech_ms, f.min_audio_samples,
    );
    match sub.list_devices().await {
        Ok((devices, current)) => {
            for (name, is_default) in devices {
                println!("  {} {}{}", if Some(&name) == current.as_ref() { "*" } else { " " },
                         name, if is_default { " (default)" } else { "" });
            }
        }
        Err(e) => println!("  (device list unavailable: {e})"),
    }

    println!("-- listening for {seconds}s --");
    let t0 = Instant::now();
    let deadline = tokio::time::sleep(Duration::from_secs(seconds));
    tokio::pin!(deadline);
    let (mut starts, mut segments) = (0u32, 0u32);

    loop {
        tokio::select! {
            _ = &mut deadline => break,
            ev = events.recv() => match ev {
                Some(VadEvent::SpeechStart) => {
                    starts += 1;
                    println!("[{:6.1}s] SpeechStart", t0.elapsed().as_secs_f64());
                }
                Some(VadEvent::SpeechEnd { samples }) => {
                    segments += 1;
                    let f = sub.framing().get();
                    println!("[{:6.1}s] SpeechEnd   {} samples ({:.2}s)",
                             t0.elapsed().as_secs_f64(), samples.len(),
                             samples.len() as f64 / f.sample_rate.max(1) as f64);
                }
                // The task reconnects on its own; the channel closes only when it gives
                // up, on a server speaking another protocol version.
                None => { println!("the subscription ended"); break }
            },
        }
    }

    println!("-- done: {starts} SpeechStart, {segments} segments --");
    // Dropping the handle detaches, and the server closes the device if this was the last
    // subscriber. The sleep lets the connection task send `unsubscribe` before exit.
    drop(sub);
    tokio::time::sleep(Duration::from_millis(300)).await;
}
