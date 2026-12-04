# audio — the microphone, Silero VAD and utterances, as a module

Sound in, utterances out, with one onestt process on the machine opening the device.
Two things ship here:

* **`audio_core`** (Rust library): the cpal input stream, the lock-free ring, the
  Silero V5 VAD thread, device ownership and hot-swap, and the seven numbers that turn
  frames, the 512-sample pieces the VAD scores one at a time, into utterances. With
  `capture` on it can open a microphone; with
  `default-features = false, features = ["client"]` it does not compile the code that
  could.
* **`mic_server`** (binary, `server` feature): a WebSocket server that owns the one open
  device and sends its utterances to every subscriber.

There is no Python here and no conversation logic: what leaves this module is PCM. How the
server is named, found, started and stopped is [server_core](../server_core/README.md)'s.

```
audio/
  rust/                        crate audio_core
    Cargo.toml                 the crate, the `capture`/`client`/`server` features and
                               the binary the last of them gates
    src/lib.rs                 what the crate is, and which half a feature buys
    src/mic.rs                 cpal input stream -> lock-free SPSC ring. The producer
                               Mutex is the echo suppression (gotcha 1)
    src/vad.rs                 RustVad: Silero V5 through ONNX Runtime. Send/Sync, and
                               one thread owns it for the loop's timing (gotcha 3)
    src/silero_vad.onnx        the Silero VAD v5.1.2 model (MIT) vad.rs embeds
    src/vad_thread.rs          the dedicated OS thread: frames, onset, pre-roll (the
                               audio from before the onset, sent in front of the
                               utterance), the assembled utterance on offset
    src/capture.rs             AudioCapture: one open device + its VAD thread,
                               hot-swappable without dropping the consumer
    src/config.rs              AudioConfig: the framing values, calibrated;
                               SERVER_ID: this module's server name and address
    src/event.rs               VadEvent: SpeechStart, SpeechEnd{samples}. Outside the
                               `capture` feature: a subscriber decodes the same type
    src/protocol.rs            ClientFrame / ServerFrame: the socket frames, for the
                               server and every subscriber
    src/hub.rs                 the subscriber hub: when the device is open, and fan-out
    src/host.rs                ServerConfig: mic_server.toml + MIC_SERVER__*
    src/client.rs              AudioSubscription: subscribe, reconnect, list/set device
    src/bin/mic_server.rs      the standalone WebSocket server
    examples/live_capture.rs   open a device directly, print what it hears
    examples/vad_from_wav.rs   the VAD over a file, no device
    examples/live_subscriber.rs a subscriber that links no cpal
  examples/subscribe.py        a subscriber in Python, the protocol by hand
  mic_server.toml              shipped host config: the address, starting device and
                               framing `mic_server` runs with
```

An application on top is a **subscriber**: it takes `audio_core` with
`default-features = false, features = ["client"]` and holds a subscription handle; a
settings screen sends `list_devices` and `set_device` over the same socket. It keeps none
of the framing constants: it adopts what the server declares. The conversation stays the
application's: an RMS floor, a voice-enabled switch, echo screening, a trigger word,
barge-in ordering, a pending queue. Barge-in is a person talking while the machine's
speaker plays, and being heard. `stt_mcp`'s `listen` is the other subscriber, for a
bounded window, the time one `listen` call keeps what it hears: 10 s by default, 30 s at
most.

## Running the server

```bash
# from audio/; the binary finds mic_server.toml from its own path under target/
cargo run --release --features server --bin mic_server --manifest-path rust/Cargo.toml

# listen to what it hears, with README.md's Quick start venv and `websockets` in it
../.venv/bin/pip install websockets
../.venv/bin/python examples/subscribe.py --seconds 20
../.venv/bin/python examples/subscribe.py --list        # enumerate devices, attach to nothing
```

The binary finds its module from its own path, never from the working directory, as
[server_core/README.md](../server_core/README.md#finding-a-module-from-a-working-directory-that-is-nothing-to-do-with-it)
describes. The header of [`mic_server.toml`](mic_server.toml) has the lookup order and
the `MIC_SERVER__*` variables that override any key. A missing file is not an error: the
compiled defaults describe a working host.

**Starting the server does not open the microphone.** An idle server holds a socket and
nothing else: no recording light, no device held against another application.

`Ctrl-C` (or `SIGTERM` / `Ctrl-Break`) ends each session with a WebSocket close frame,
code 1001, then releases the device. A subscriber that stopped reading holds its session
until `server_core::SHUTDOWN_GRACE_S` runs out, the log says `sessions still open`, and
the device is released all the same, so it cannot keep the microphone open after a stop
request.

## Who holds the microphone

One process: `mic_server`. When two processes open one input device, on Windows the one
that loses can get silence, not an error
([docs/history.md](../docs/history.md#two-singletons-and-why-the-servers-are-the-shape-they-are)).

* **`cpal` is behind the `capture` feature**, and only `mic_server` turns it on. A
  subscriber compiles none of it.
* **A client that finds nothing listening starts the server** under `start.lock`, so
  clients racing at a cold start start one between them
  ([server_core/README.md](../server_core/README.md#the-two-rules-this-crate-exists-to-hold)).
* **The device opens with the first subscriber and closes with the last.** Detaching
  happens in `Subscription::drop`, so a session that ends by disconnect, by error or by a
  dropped future releases the microphone the same way as one that sends `unsubscribe`.

Every attach and detach is logged with the peer address, the subscriber count and how
long the subscription lasted:

```
[Hub] 127.0.0.1:56086 attached (#5) — 1 subscriber(s), device "default"
[Hub] 127.0.0.1:56086 detached (#5) after 5.0s — 0 subscriber(s) left
[Hub] no subscribers left — microphone released
```

That log answers who was listening and for how long, including every `listen` window
`stt_mcp` opens.

## Server protocol

WebSocket at `/ws`: `subscribe`, then each utterance as a `segment` header and the binary
frame of int16 mono PCM after it, a long one past `MAX_SEGMENT_SAMPLES` as consecutive
segments. A subscriber sends `so_far` for the utterance still being recorded, answered
as a `partial` header and its binary frame. The frames are serde enums in
`audio_core::protocol`;
[docs/protocol.md](../docs/protocol.md#the-audio-socket) is the wire, `ready` and what a
refusal says included.

## Rust API

```rust
// Own the device (what mic_server does) — `capture` feature
let mut cap = audio_core::AudioCapture::new(AudioConfig::default());
let mut events = cap.start(None)?;               // None = the system default device
while let Some(ev) = events.recv().await { /* SpeechStart | SpeechEnd { samples } */ }

// Own nothing (what a subscriber and stt_mcp do) — `client` feature, no cpal linked
let (sub, mut events) = AudioSubscription::subscribe(&cfg, None).await?;
let framing = sub.framing().get();               // what the server declared
while let Some(ev) = events.recv().await { /* the same VadEvent type */ }
drop(sub);                                       // detach; the device closes if last
```

`VadEvent` is one type on both paths: in `mic_server` the VAD thread emits it, and in a
subscriber it is decoded from the socket.

A task owns the connection, not the caller: it reconnects and re-subscribes on its own
and re-reads `ready` each time, so a subscription to a restarted server reports that
server's framing. Every attach ends on the server's answer: `subscribe` returns on
`subscribed`, and an `error`, a server that cannot open a microphone among them, is its
`Err`; a re-subscribe answered with `error` is a failed attempt. A `ready` the client
cannot read is the `Err` of `subscribe` and of the device queries, and a failed attempt
on a reconnect; a `ready` declaring a protocol it does not speak ends a reconnect. The
first attempt to reconnect waits 2 s, and each failed one doubles the wait before the
next, up to `start_timeout`. A server killed mid-session costs the segment in flight.

## Knobs

Defaults live in `AudioConfig::default` (`rust/src/config.rs`), the reason for each in the
field docs. `mic_server.toml` sets transport keys only; its framing values are commented
out, so each value is set in one place.

| Knob | Default | What it is |
|---|---|---|
| `sample_rate` | 16000 | Silero V5's rate, and Whisper's; a device that cannot deliver it is resampled. No other rate has been calibrated. Silero runs at 8000 and 16000 alone: `mic_server` refuses to start on any pair of this and `mic_chunk_samples` but 16000 with 512 and 8000 with 256, naming both in its log. |
| `mic_chunk_samples` | 512 | 32 ms at 16 kHz, the chunk the Silero V5 ONNX graph is built for: a property of the model, not a tuning knob. Silero runs 512 samples at 16000 and 256 at 8000, and `mic_server` refuses to start on any other pair, naming both in its log. |
| `min_audio_samples` | 1600 | 100 ms, the floor below which a segment is a click on the desk. Declared, **not applied here** (gotcha 4). |
| `preroll_frames` | 25 | About 800 ms of lead-in, so the first word arrives whole ([why](../docs/history.md#pre-roll-800-ms-because-silero-is-late-by-design)). |
| `vad_silence_ms` | 1500 | The silence that ends an utterance, and the knob an operator, the person who runs the servers on a machine, is most likely to move ([why 1500, and the 2300 example](../docs/history.md#vad_silence_ms-1500-in-the-module-2300-on-one-desk)). |
| `vad_min_speech_ms` | 300 | Rejects a cough that tripped one frame. |
| `vad_speech_threshold` | 0.5 | Silero speech probability. |
| `host` / `port` | 127.0.0.1 : 41772 | `SERVER_ID` in `rust/src/config.rs` ([why 41772](../docs/history.md#port-41772-after-8772-was-taken-2026-09-05)). |
| `device` | *(empty = system default)* | The starting device; `set_device` moves it at runtime. Set it for a machine whose default input is the wrong one. |

## Gotchas

**1. The ring-buffer producer `Mutex` is the echo suppression.** The cpal callback takes
`try_lock()` and drops the frame when the lock is contended. Removing the Mutex, including
through `Option::take()`, brought the speakers back into the microphone
([three removals](../docs/history.md#the-microphone-mutex-is-the-echo-suppression-three-removals)).
`a_mutex_guarded_producer_takes_try_lock_and_push` in `mic.rs` does not reach
`MicCapture::start`.

**2. The VAD thread must not take a `speaker_active` flag.** It is the obvious echo fix and
it breaks barge-in (same history section). `vad_thread_start_takes_no_speaker_flag` fails
to compile if the parameter is added.

**3. The VAD loop is a plain OS thread, not a tokio task**
([why](../docs/history.md#the-vad-loop-is-an-os-thread-not-a-tokio-task)).

**4. `min_audio_samples` is declared, not enforced.** Nothing in this crate drops a segment
on it; the consumer that pays for the next step checks it
([docs/history.md](../docs/history.md#gotchas), item 5).

**5. A slow subscriber is skipped, not waited for.** Each subscriber's channel holds 8
events, and a segment is two of them, a `SpeechStart` and the `SpeechEnd` that carries it;
a subscriber further behind gets a warning and loses the event, the segment among them.
Waiting on it would stall the microphone for every other subscriber.

**6. The ONNX runtime library links statically into `mic_server`.** On Windows `ort` puts
`DirectML.dll`, the one sidecar `mic_server` needs, beside the artifact at build time, in
the workspace's one `target/<profile>/` with the four binaries, and a consumer gets it by
depending on the crate. What a `mic_server` copied away from it does on Windows is
measured in [docs/history.md](../docs/history.md#gotchas); the Linux build has no such
file ([docs/release.md](../docs/release.md#what-the-linux-archive-needs)).

**7. A running server blocks its own rebuild**
([docs/history.md](../docs/history.md#gotchas), item 2). Stop it before rebuilding.

## Lifecycle

`Hub` holds one `AudioCapture` and a subscriber list behind a `std::sync::Mutex`, not
tokio's: nothing awaits while holding it, and a synchronous lock lets `Subscription::drop`
detach. Attaching opens the device if it was closed; detaching closes it if it was the
last. `set_device` hot-swaps the open device without dropping any subscription, and with
nobody attached it records the choice for the next open. One that can open neither the
device it names nor the one it was on ends every subscribed session, as
[docs/protocol.md](../docs/protocol.md#client-to-server-six-verbs) states.

## Tests

This module's suite is the three `audio_core` lines in
[CONTRIBUTING.md](../CONTRIBUTING.md#getting-a-checkout-to-green). The client line builds
with no cpal in it, and that it compiles is one of the checks. The server line starts the
built `mic_server` and reads its log (`rust/tests/mic_server_log.rs`); nothing subscribes,
so no device opens.

Live probes are examples, not tests: three of them hear a real device, and `vad_from_wav`
needs a recording of speech, which the tree does not carry. From `audio/`; the last two
attach to a `mic_server` already running and start none, and the last runs in the venv of
Running the server:

```bash
cargo run --features capture --example live_capture   --manifest-path rust/Cargo.toml
cargo run --features capture --example vad_from_wav   --manifest-path rust/Cargo.toml -- speech.wav
cargo run --no-default-features --features client --example live_subscriber --manifest-path rust/Cargo.toml
../.venv/bin/python examples/subscribe.py --seconds 20
```
