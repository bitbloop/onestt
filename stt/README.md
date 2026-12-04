# stt — Whisper speech-to-text, as a module

PCM in, text out, on the CPU. A library and three binaries ship here:

* **`stt_core`** (Rust library): the worker protocol, the config with its calibrated
  values, the host half (config file, path resolution, bring-up, bounded shutdown) and a
  WebSocket client. Embed it and drive `SttWorker` yourself, or connect to the server and
  own no model. The host is the Rust side of the pipe to the Python worker, and its
  bring-up starts that worker, reads its `hello` and warms the model.
* **`stt_server`** (binary, `server` feature): a WebSocket server. Send a header and a
  binary WebSocket frame of int16 PCM, get back what was said.
* **`stt_mcp`** (binary, `mcp` feature): `transcribe_file` and `listen` over the Model
  Context Protocol, on stdio. A client of `stt_server` and `mic_server`: it holds no
  model and can open no microphone.
* **`onestt`** (binary, `cli` feature): `transcribe` and `listen` as a command. It calls
  the same library functions as `stt_mcp`'s two tools.

The Python half (`python/`) is the worker: faster-whisper, the CPU placement check, and
the filter for Whisper's hallucinations on silence. It runs as a subprocess and must
create no CUDA context (gotcha 1). It reaches its protocol through `worker_core/`, and the
server reaches its own bring-up, how a server is found and started, through
`server_core/`: the two domain-free peers, each with a README saying what it is.

```
stt/
  python/
    worker_stt.py              the worker entry, what stt_server spawns. Reads
                               STT_MODEL / STT_COMPUTE_TYPE / STT_LANGUAGE, and under
                               `auto` STT_LONGEST_REQUEST_S / STT_ANSWER_WITHIN_S, from
                               the environment, with no fallbacks
    stt_worker/
      __init__.py              the package; imports nothing at import time, so
                               `stt_gating` loads without faster-whisper
      transcriber.py           faster-whisper wrapper: CPU placement, compute-type
                               table, thread count, resample, the `auto` model pick
                               (the model `auto` keeps for this machine)
      stt_gating.py            the gate that drops Whisper's silence hallucinations
      test_stt_gating.py       what the gate must and must not throw away
    test_worker_stt.py         the no-CUDA-context child-process test + the CPU matrix,
                               the worker's answers and environment, the thread count,
                               the resample, the VAD filter and the `auto` pick
    test_packaging.py          pyproject.toml and requirements.txt install the same
                               things, and the protocol distribution is named
    pyproject.toml             this directory as a distribution, `stt-worker`
    conftest.py                puts stt/python and worker_core/python on sys.path for
                               pytest
  rust/                        crate stt_core
    Cargo.toml                 the crate, its features (host/server/client/listen/mcp/cli)
                               and the three binaries they gate
    src/lib.rs                 what the crate is, and the two rules it keeps
    src/config.rs              SttConfig: what STT runs, and where each value came
                               from; SERVER_ID: this module's server name and address
    src/protocol.rs            ClientFrame / ServerFrame, the socket frames as serde
                               enums, read by every client
    src/pipeline.rs            SttWorker: the worker protocol, and int16 -> f32 base64
    src/host.rs                config file, module path resolution, worker env,
                               bring-up, bounded shutdown; used by the three binaries
    src/client.rs              SttClient: connect (auto-start under start.lock),
                               transcribe, stop
    src/wav.rs                 read_pcm16_mono: a WAV as the PCM this transcribes
    src/cli.rs                 what a caller is told: Transcript, Heard, Fault, the
                               four exit codes and the list --help prints, both
                               renderings of an answer, and the test holding
                               docs/cli.md to them. In every build
    src/transcribe.rs          transcribe_file: a WAV through the server, shared by
                               `stt_mcp` and `onestt` behind `client`
    src/listen.rs              the bounded window on the room, its three possible
                               answers and the privacy bounds, shared by `stt_mcp` and
                               `onestt` behind `listen`
    src/bin/stt_server.rs      the standalone WebSocket server
    src/bin/stt_mcp.rs         the MCP server (stdio): transcribe_file, listen
    src/bin/onestt.rs          the command line: transcribe FILE, listen [--seconds N],
                               --json on either
    src/bin/common/mod.rs      the log setup and server resolution stt_mcp and onestt
                               share
    tests/mock_worker_stt.py   a worker with no model, for protocol tests
    tests/end_to_end_mock.rs   the built stt_server, started as a process, spawning
                               that mock over a real pipe and answering a real socket
    tests/published_promises.rs  README.md's Rust floor against Cargo.toml, and
                               THIRD_PARTY_NOTICES.md against the lock
    examples/live_client.rs    a WAV through a real server, over the socket
  examples/transcribe_file.py  spawn the worker directly and transcribe (no server)
  examples/say_transcribe.py   the socket protocol, as a Python client
  stt_server.toml              shipped host config, read by the three binaries
  requirements.txt             the whole worker install
```

An application on top is a **client**: it takes `stt_core` with `features = ["client"]`,
and a server address plus an optional server binary are all it configures. It ships no
STT worker script and no code that can load a Whisper model. When the server is
unreachable, `SttClient` returns an `Err`, and what becomes of the utterance is the
application's; no model is loaded locally. The application still owns the conversation:
the RMS floor before it spends a transcription, echo screening, the trigger word, barge-in
ordering and the pending queue. Barge-in is a person talking while the machine's speaker
plays, and being heard. Nothing in `stt/` imports a consumer or `audio_core`'s capture
half.

## Running the server

Set `python_exe` in `stt_server.toml` first: the absolute path of the interpreter that
has `requirements.txt` installed. Without it, or without `python/worker_stt.py` under the
module directory it resolved, the server refuses to start before it binds, since a server
with no worker would answer every utterance with a spawn failure. `stt_server` refuses the
same way on a `stt.sample_rate` outside `SAMPLE_RATES`, the range it takes on a request.

```bash
# from stt/; the binary finds stt_server.toml from its own path under target/
cargo run --release --features server --bin stt_server --manifest-path rust/Cargo.toml

# transcribe a WAV over the socket, with README.md's Quick start venv and `websockets` in it
../.venv/bin/pip install websockets
../.venv/bin/python examples/say_transcribe.py speech.wav
```

The header of [stt_server.toml](stt_server.toml) and
[server_core/README.md](../server_core/README.md#finding-a-module-from-a-working-directory-that-is-nothing-to-do-with-it)
say where the file is looked for, never in the working directory, and how
`STT_SERVER__` + a key path overrides any key.

The server binds the port, then warms the worker, so a client that connects during the
model load waits on the worker lock instead of getting connection-refused.

`Ctrl-C` (or `SIGTERM` / `Ctrl-Break`) closes sessions and then stops the worker, each
wait bounded by `server_core::SHUTDOWN_GRACE_S`. A session in the middle of a
transcription gets its answer first, and every session then gets a WebSocket close frame,
code 1001. A transcription that outlasts the grace leaves its session open, and the log
says `sessions still open`. If the worker's grace runs out too, the process logs it and
exits, the worker, still transcribing, is killed as the process exits, and that session's
client gets no close frame. A server
killed with no shutdown step (`SIGKILL`) leaves its worker to notice: an idle one sees
stdin EOF and exits, and one in a transcription finishes it and exits when it writes the
answer to the closed pipe.

## MCP server

`stt_mcp` is the same transcription behind the Model Context Protocol, over stdio.

| tool | in | out |
|------|----|-----|
| `transcribe_file` | `path` — a 16-bit mono WAV on this machine | the words, as text |
| `listen` | `seconds` — optional, default 10, capped at 30 | what was said into this machine's microphone during the window |

Both return **text only**: no audio is returned inline (a second of 16 kHz PCM is
about 11,000 tokens base64-encoded) and nothing is written to disk.

A `listen` window nobody spoke in is an answer; one that closed while somebody was still
speaking returns that sentence's words up to the close as its last line, where the mic
server gives them, then a note saying speech was still underway, and never answers as a
quiet room; a mic server that
cannot open a microphone is a tool error carrying the server's reason.

`transcribe_file` reads only a regular file of at most `stt_core::protocol::MAX_PCM_BYTES`,
the one frame a request carries, and on Windows no network share or device path. Any other
path is refused with a line naming it and the rule; a FIFO or a device is refused before it
is opened, so the call never waits on one.

Register it with the absolute path of the built binary and absolute paths in the env,
because a launcher's working directory and PATH are not a shell's. `<checkout>` is the
absolute path of this repository's root; on Windows the binaries end in `.exe`.

```json
{ "mcpServers": { "stt": {
    "type": "stdio",
    "command": "<checkout>/target/release/stt_mcp",
    "args": [],
    "env": {
      "STT_SERVER_CONFIG": "<checkout>/stt/stt_server.toml",
      "MIC_SERVER_CONFIG": "<checkout>/audio/mic_server.toml",
      "MIC_SERVER_EXE": "<checkout>/target/release/mic_server"
    } } } }
```

Or, for every project on the machine, through the CLI:

```bash
claude mcp add -s user stt <checkout>/target/release/stt_mcp \
  -e STT_SERVER_CONFIG=<checkout>/stt/stt_server.toml \
  -e MIC_SERVER_CONFIG=<checkout>/audio/mic_server.toml \
  -e MIC_SERVER_EXE=<checkout>/target/release/mic_server
```

The key `stt` names the registration, and the MCP client takes the namespace of its tools
from that key (`mcp__stt__listen`); `stt` is also the name `stt_mcp` gives itself.

`claude mcp remove -s user stt` undoes it. **User scope gives every session of your
account `listen`**, which records the room. Its bounds are stated once, in the module doc
of `rust/src/listen.rs`; read them before registering it that way.

`stt_server` must be built beside `stt_mcp` (the same `target/release`), or auto-start has
nothing to start. `mic_server` builds into that same directory, since the workspace has
one `target/`. `MIC_SERVER_EXE` names it for any other layout; without that variable the
binary looks beside itself first and then under the checkout's `target/<profile>/`,
preferring the profile it was built in. The two `MIC_SERVER_*` variables matter only to
`listen`; a session that only transcribes files can omit them.

`initialize` reaches no server, so it answers inside the client's `MCP_TIMEOUT`; the
first tool call pays any model load. Nothing warms a microphone nobody asked for.

## Command line

`onestt` runs the same two drivers as the MCP tools, as a command. Build it with the
`cli` feature; it holds no model and links no capture code.

```bash
cargo build --release --features cli --bin onestt --manifest-path rust/Cargo.toml

onestt transcribe /abs/path/speech.wav      # what was said in a 16-bit mono WAV
onestt listen --seconds 5                   # what was said into the room, bounded
onestt --version
```

The transcript goes to **stdout** and nothing else does, so `onestt transcribe x.wav >
words.txt` holds only the answer, the words or the no-speech note; the log is on stderr,
at `info` unless `RUST_LOG` says otherwise. [docs/cli.md](../docs/cli.md) is the manual: `--json`, the keys of every
answer, the exit codes and a cold machine. A test in `src/cli.rs` holds it to the code.

It resolves the servers as `stt_mcp` does, and a `transcribe` reads no audio config. The
two Python examples are the socket protocol written out for someone implementing a
client; from a shell, use `onestt`.

## Server protocol

WebSocket at `/ws`: a `transcribe` header and one binary frame of int16 mono PCM in, a
`text` or an `error` frame out. The frames are serde enums in `stt_core::protocol`;
[docs/protocol.md](../docs/protocol.md#the-stt-socket) has every frame, the version, and
what a refusal says.

## The worker

`stt_server` drives `python/worker_stt.py` over the
[worker pipe](../docs/protocol.md#the-worker-pipe): the `hello` first, then `stt_warmup`
and `transcribe`, each answered with a verdict, the `done` line that ends the answer and
carries `ok` (a `done` without it is read as a failure).

The host states the worker's whole environment (`host::worker_envs`), because nothing
underneath builds a `PYTHONPATH` from a directory layout:

| variable | why it is there |
|---|---|
| `PYTHONPATH` | `stt/python` (the `stt_worker` package) + `worker_core/python` (`worker_proto`). Both directories are also installable distributions, `stt-worker` and `worker-proto`, each with a `pyproject.toml`, for an interpreter not started from a checkout |
| `CUDA_VISIBLE_DEVICES=""` | nothing the worker loads can reach a GPU, even through a future dependency |
| `STT_MODEL`, `STT_COMPUTE_TYPE`, `STT_LANGUAGE` | what STT runs. The worker has no fallbacks: a value the host fails to pass stops the worker at startup, where it is visible |
| `STT_LONGEST_REQUEST_S`, `STT_ANSWER_WITHIN_S` | what `auto` picks a model against: the seconds of audio in one frame of `MAX_PCM_BYTES` at `stt.sample_rate`, and the seconds the host reads an answer within before it kills the worker. Read when `STT_MODEL` is `auto`, and missing there, STT is unavailable as for the three above |

## Rust API

```rust
// Own a worker (what stt_server does)
let cfg  = stt_core::host::ServerConfig::load()?;
let host = stt_core::host::SttHost::new(&cfg);
let mut worker = host.build_worker();
stt_core::host::bring_up(&host, &mut worker, "warmup").await;
let text = stt_core::pipeline::transcribe_pcm(&mut worker, &pcm_bytes, 16_000).await?;

// Own nothing (what an application and stt_mcp do) — `client` feature
let mut stt = stt_core::client::SttClient::connect(&client_cfg).await?;
let text = stt.transcribe(&samples_i16, 16_000).await?;
stt.stop().await?;
```

`SttClient::connect` starts a server if none is listening, under `start.lock`;
[server_core/README.md](../server_core/README.md#the-two-rules-this-crate-exists-to-hold)
has the two rules that bring-up holds.

## Knobs

Defaults live in `SttConfig` (`rust/src/config.rs`), with the reason for each in the field
docs. `stt_server.toml` sets transport keys only and leaves the rest commented out, so each
value is set in one place.

| Knob | Default | Where it came from |
|---|---|---|
| `stt.model` | `auto` | The most accurate of `medium.en`, `small.en` and `base` (`medium`, `small` and `base` for another language) whose decode of the longest request this machine is timed to answer inside the 120 s the host waits, at each worker start: [docs/history.md](../docs/history.md#the-default-model-is-picked-for-the-machine-2026-12-02). `medium.en` made the fewest errors of five models on an accented speaker: [docs/history.md](../docs/history.md#the-shipped-model-measured-on-an-accented-speaker-2026-11-11). A model's name loads that model and times nothing. |
| `stt.compute_type` | `int8` | The CPU-native CTranslate2 quantization. `transcriber.py` replaces anything off its CPU table with it, with a warning. |
| `stt.language` | `en` | Empty does not mean auto-detect here; `SttConfig::language` says why. |
| `stt.sample_rate` | 16000 | Whisper's own rate, declared in `ready`; any other rate costs a resample. |
| `host` / `port` | 127.0.0.1 : 8771 | `SERVER_ID` in `rust/src/config.rs`, from which both the server's and the client's defaults come. |
| `python_exe` | *(none — required)* | No compiled default: [docs/history.md](../docs/history.md#the-interpreter-that-resolved-to-the-wrong-python-2026-08-27). `stt_server` needs it set here or as `STT_SERVER__PYTHON_EXE`. |
| `module_dir` | *(empty = probe)* | Empty means find the directory holding `python/worker_stt.py`. The probe finds none for `stt_server` as an installed binary outside the checkout. |

There is no device knob; the next section says why.

## STT is CPU-only, by construction

There is no `device` field in `SttConfig` or key in `stt_server.toml`, `TranscriberConfig`
takes none, `transcriber.py` pins `_DEVICE = "cpu"`, and the host gives the worker
`CUDA_VISIBLE_DEVICES=""`. [docs/history.md](../docs/history.md#stt-on-the-cpu-4-12x-measured-2026-08-02)
has why, and [CONTRIBUTING.md](../CONTRIBUTING.md#what-not-to-undo) names the tests that
fail if any of that is re-added.

A machine with GPU memory to spare gets no option for it; running on a GPU means changing
`transcriber.py`.

## Gotchas

**1. A CUDA context in the worker is a regression no error reports.** The worker must
start while another process on the machine holds a GPU model. `test_worker_stt.py`
asserts the context, not the import, from a child process that answers in a file;
[docs/history.md](../docs/history.md#the-guardrail-that-could-not-fail-2026-08-27) has
why both, and the earlier version of this test, which could not fail.

**2. Whisper hallucinates on silence.** Near-silence reliably transcribes to "Thank you." /
"Thanks for watching!" / subtitle credits. `stt_gating.py` filters them; without it,
background noise makes the assistant answer questions nobody asked. Its tests state what
must and must not survive.

**3. The audio floor belongs to the consumer.** `listen` checks `min_audio_samples` before
it spends a transcription; an application checks before it opens a socket.
[docs/history.md](../docs/history.md#gotchas), item 5.

**4. A worker restart does not warm the model.** `ManagedWorker` respawns a dead worker
with no model loaded and runs no warmup, so the retried request pays the load, and a
worker that cannot load fails that request rather than its warmup. A host embedding
`stt_core` goes through `host::take_ready_worker`, as `stt_server` does (Lifecycle, below).

**5. A running server blocks its own rebuild** on Windows:
[docs/history.md](../docs/history.md#gotchas), item 2. Check which binary a live probe is
running before trusting its result.

**6. The interpreter is not "python".** Every launcher, MCP registration and service entry
names the absolute interpreter path:
[docs/history.md](../docs/history.md#the-interpreter-that-resolved-to-the-wrong-python-2026-08-27).

## Lifecycle

The server parks one worker and locks it per request. `bring_up` starts the process and
warms the model; `take_ready_worker` notices a dead process and repeats that before the
request, so the model load after a crash is read under the warmup's bound and passes the
warmup's check.

A transcription failure returns an `error` frame to that client and **does not put the
worker back**, so the next request re-runs bring-up. Two failures leave the old worker
unfit to reuse: a worker that died mid-request has been respawned by `ManagedWorker` with
no model warmed, and the retried request that loads its model failed (yet `is_running()`
is true for it); a worker that timed out still has a `done` line coming that the next
request would read as its own answer. The cost is one model load after a failure.

The server outlives the clients that start it, so the next session's first call is warm.
An idle server holds a socket and its resident model, over a gigabyte for `medium.en`
once it has transcribed, and no GPU.
[docs/history.md](../docs/history.md#two-singletons-and-why-the-servers-are-the-shape-they-are)
says why it is a singleton.

## Tests

This module's suite is the `stt_core` lines and the `stt/python` half of the pytest line
in [CONTRIBUTING.md](../CONTRIBUTING.md#getting-a-checkout-to-green), which also says
which of them starts the built `stt_server` as a process. The test in `src/cli.rs` that
reads `docs/cli.md` has no feature gate, because the answers and exit codes are in every
build, so a stale `docs/cli.md` fails under every one of those lines.

Live probes are examples, not tests, because they start a real server and load a real
model. From `stt/`, with the venv of Running the server:

```bash
../.venv/bin/python examples/transcribe_file.py speech.wav        # worker directly, no server
../.venv/bin/python examples/say_transcribe.py speech.wav         # over the socket
cargo run --features client --example live_client --manifest-path rust/Cargo.toml -- speech.wav
```

[docs/history.md](../docs/history.md) has the measurements behind the constants and the
guardrail tests.
