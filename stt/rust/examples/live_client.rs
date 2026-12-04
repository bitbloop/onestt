//! A real client against a real `stt_server`, for what the fake server in `client.rs`'s
//! tests cannot cover: the TCP probe, the `start.lock` race, spawning a server with its
//! stdout redirected, and a transcript from an actual model.
//!
//! ```text
//! live_client <wav>              connect (auto-starting a server if none is up), transcribe
//! live_client <wav> --no-start   fail instead of starting one — the "is it already up" check
//! ```
//!
//! ```text
//! cargo run --release --manifest-path stt/rust/Cargo.toml --features client \
//!     --example live_client -- speech.wav
//! ```
//!
//! It prints one labelled value per line on stdout. The WAV must be 16-bit PCM mono, and
//! the rate in its header is the rate sent.

use std::path::Path;
use std::time::Instant;

use stt_core::SERVER_ID;
use stt_core::client::{SttClient, SttClientConfig};
use stt_core::wav::read_pcm16_mono;

#[tokio::main]
async fn main() {
    // No tracing subscriber: that crate is behind `host`, which a client does not link.
    // The `before` line says whether a server had to be started, and a started server
    // logs to `<state>/stt_server.log`.
    let args: Vec<String> = std::env::args().collect();
    let Some(wav) = args.get(1).filter(|a| !a.starts_with("--")) else {
        eprintln!("usage: live_client <wav> [--no-start]");
        std::process::exit(2);
    };
    let no_start = args.iter().any(|a| a == "--no-start");

    let (samples, rate) = match read_pcm16_mono(Path::new(wav)) {
        Ok(x) => x,
        Err(e) => {
            println!("error  : {e}");
            std::process::exit(1);
        }
    };

    // `server_core` finds the module and the server binary from this executable's
    // location, so the workspace's `target/` is found wherever cargo put the example.
    let module = server_core::module_root(&SERVER_ID)
        .unwrap_or_else(|| server_core::module_dir_from_config(&SERVER_ID));
    let exe = (!no_start)
        .then(|| {
            let own = std::env::current_exe().ok();
            server_core::server_exe(&SERVER_ID, &module, None, own.as_deref())
        })
        .flatten();
    let cfg = SttClientConfig {
        exe,
        workdir: module,
        ..Default::default()
    };

    println!("wav    : {} ({} samples @ {}Hz, {:.2}s)", wav, samples.len(), rate,
             samples.len() as f64 / rate.max(1) as f64);
    println!("addr   : {}", cfg.addr);
    println!("exe    : {}", cfg.exe.as_ref().map_or("(auto-start off)".into(), |e| e.display().to_string()));
    println!("state  : {}", cfg.state_dir.display());
    // Whether a server was already up, which cannot be told after `connect`.
    println!("before : {}", match tokio::net::TcpStream::connect(&cfg.addr).await {
        Ok(_) => "a server is already listening",
        Err(_) => "nothing listening — connect() has to start one",
    });

    let t0 = Instant::now();
    let mut client = match SttClient::connect(&cfg).await {
        Ok(c) => c,
        Err(e) => {
            println!("error  : {e}");
            std::process::exit(1);
        }
    };
    println!("connect: {}ms", t0.elapsed().as_millis());
    println!("ready  : {}Hz, language '{}', protocol {}",
             client.sample_rate, client.language, client.protocol);

    let t1 = Instant::now();
    match client.transcribe(&samples, rate).await {
        Ok(text) => {
            println!("time   : {}ms", t1.elapsed().as_millis());
            println!("chars  : {}", text.len());
            println!("text   : {text}");
        }
        Err(e) => {
            println!("error  : {e}");
            let _ = client.stop().await;
            std::process::exit(1);
        }
    }
    let _ = client.stop().await;
    println!("exit   : 0");
}
