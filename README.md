# onestt

[Project page](https://bitbloop.github.io/onestt/)

A caller runs `onestt transcribe`, `onestt listen`, `stt_mcp`, or a library client, and
holds no model and opens no device. Two singleton servers on loopback are the ears: a
microphone that hands out utterances, and a speech-to-text server that turns them into
words. A caller that finds no server starts one.

Speech recognition is [faster-whisper](https://github.com/SYSTRAN/faster-whisper) in one
Python subprocess, on the CPU; [the CPU section](#stt-is-cpu-only-by-construction) says
why. Voice activity detection is [Silero V5](https://github.com/snakers4/silero-vad)
through ONNX Runtime, in Rust, in the process that owns the microphone. Everything else
is Rust.

What ships:

* **`stt_server`** — a WebSocket server on `ws://127.0.0.1:8771/ws`. Send a header and a
  frame of int16 PCM (one WebSocket message), get back what was said.
* **`mic_server`** — a WebSocket server on `ws://127.0.0.1:41772/ws`. It is the one
  onestt process that opens the input device, and it sends utterances to every subscriber.
  Starting it does not open the microphone; the first subscriber does.
* **`stt_mcp`** — `transcribe_file` and `listen` over the Model Context Protocol, on
  stdio, for an MCP client such as Claude Code. A client of the two servers: it holds no
  model and links no capture code.
* **`onestt`** — the same two calls as a command: `onestt transcribe speech.wav` and
  `onestt listen --seconds 5`.

The code is four crates. `stt_core` and `audio_core` are the two domains;
`onestt_server_core` (lib `server_core`) and `onestt_worker_core` (lib `worker_core`) are
the layers under them, with no domain in them: how a module's server is named, found,
started and stopped, and how a Python worker is spawned and kept alive. None of the four
is on a registry.

## Quick start

On Linux, with Rust, a C toolchain, and Python 3.12 or newer with its `venv` module
installed (`apt install build-essential python3-venv` on Ubuntu); 3.12 is what CI runs.
This runs Whisper `base`, a tenth of `medium.en`'s first download; drop the
`STT_SERVER__STT__MODEL` line and the server picks the model for the machine, which was
`medium.en` on the one 12-core desktop measured, a Ryzen 9 9900X
([Knobs](stt/README.md#knobs)).

```bash
git clone https://github.com/bitbloop/onestt && cd onestt
cargo build --release --features server,cli --bin stt_server --bin onestt \
    --manifest-path stt/rust/Cargo.toml
python3 -m venv .venv && .venv/bin/pip install -r stt/requirements.txt

export STT_SERVER__PYTHON_EXE="$PWD/.venv/bin/python"
export STT_SERVER__STT__MODEL=base
./target/release/onestt transcribe /abs/path/to/speech.wav    # a 16-bit WAV
```

`onestt` finds no server, starts `stt_server` beside it in the background and prints what
was said. The server stays up, so the next call skips the model load; `pkill stt_server`
stops it.

## Requirements

* **Rust 1.88** or newer, and a C toolchain, which Rust links with on Linux:
  `apt install build-essential` on Ubuntu. `rust-toolchain.toml` pins 1.99.1, which rustup
  installs at the first build: cargo 1.100 breaks the Windows build of `mic_server`
  ([docs/history.md](docs/history.md#cargo-1100-breaks-the-ort-build-on-windows-2026-12-04)).
  CI builds on that pin, and clippy's `incompatible_msrv` lint flags a standard-library API
  newer than the floor.
* **Python 3.12** or newer, with `stt/requirements.txt`, for `stt_server` alone; its
  absolute path is a setting ([Install](#install)). On Ubuntu, the venv that holds them
  needs `apt install python3-venv`. `mic_server` and every client are Rust alone.
* **A microphone** only for `mic_server` and the `listen` window, the seconds `listen`
  records.
* **No GPU.** Nothing here uses one, and there is no setting to make it.
* **On Linux, to build `mic_server`**: the ALSA headers for the capture half, the OpenSSL
  headers for the build's download of ONNX Runtime, and `pkg-config`, which finds both:
  `apt install libasound2-dev libssl-dev pkg-config`.

## Install

Nothing is published to a registry. Build from a clone, `cargo install` from a clone, or
unpack the archive a tag builds.

**Build from a clone.** The four binaries land in one `target/` at the root. The ONNX
runtime the VAD loads is linked into `mic_server`, and on Windows the build places
`DirectML.dll` beside it, the one library `mic_server` loads from there.

```bash
git clone https://github.com/bitbloop/onestt
cd onestt
cargo build --release --features server --bin stt_server   --manifest-path stt/rust/Cargo.toml
cargo build --release --features mcp    --bin stt_mcp      --manifest-path stt/rust/Cargo.toml
cargo build --release --features cli    --bin onestt       --manifest-path stt/rust/Cargo.toml
cargo build --release --features server --bin mic_server   --manifest-path audio/rust/Cargo.toml
```

**`cargo install`, for the three binaries that link no runtime library.** `stt_server`,
`stt_mcp` and `onestt` do not link ONNX, so they run from any directory:

```bash
cargo install --path stt/rust --features server,mcp,cli               # into ~/.cargo/bin
cargo install --path stt/rust --features server,mcp,cli --root ~/.local   # or any directory you can write
```

An installed `stt_server` still needs a checkout for `python/worker_stt.py` and
`worker_core/python`. It looks in each directory above itself, stopping at the first one
another account owns, or root owns and others can write into, such as `/tmp`
([the rule](server_core/README.md#finding-a-module-from-a-working-directory-that-is-nothing-to-do-with-it)).
Finding none, it refuses to start until it is told where one is:

```bash
STT_SERVER__MODULE_DIR=/abs/path/to/onestt/stt STT_SERVER__PYTHON_EXE=/abs/path/python stt_server
```

`mic_server` is `audio_core`'s binary, so it is not in that install: start it from
`target/<profile>/`, or, on Windows, copy `DirectML.dll` with it
([Gotchas in docs/history.md](docs/history.md#gotchas)).

**The archive a tag builds.** A `v*` tag attaches one archive per platform to the GitHub
release, with the four binaries. [docs/release.md](docs/release.md) has its contents and
what it leaves to the machine it lands on; `stt_server` from it still needs a checkout.

Then install the worker's packages into the interpreter `stt_server` will spawn. On Ubuntu
that is a venv's, such as the Quick start's `.venv/bin/python`: the system `python3` has
no pip, and with `python3-pip` it refuses to install outside a venv (PEP 668).

```bash
<that interpreter> -m pip install -r stt/requirements.txt
```

**Name that interpreter, or `stt_server` will not start.** There is no compiled default,
and the path is absolute
([why](docs/history.md#the-interpreter-that-resolved-to-the-wrong-python-2026-08-27)):

```toml
# stt/stt_server.toml
python_exe = "C:/Users/you/.venvs/stt/Scripts/python.exe"   # or /home/you/.venvs/stt/bin/python
```

```bash
STT_SERVER__PYTHON_EXE=/abs/path/to/python ./target/release/stt_server
```

## Run

From a shell, use `onestt`. It starts `stt_server` if none is listening, so on a cold
machine the first command pays the model load:

```bash
./target/release/onestt transcribe /abs/path/speech.wav
./target/release/onestt listen --seconds 5      # records the room, bounded and logged
```

[docs/cli.md](docs/cli.md) is the manual: stdout and stderr, `--json`, every answer and
the exit codes.

To run a server in the foreground:

```bash
# stt/stt_server.toml is found from the binary's path, not the working directory
./target/release/stt_server

# the socket protocol written out in Python, run by the Quick start's venv
.venv/bin/pip install websockets
.venv/bin/python stt/examples/say_transcribe.py speech.wav
```

That example and `stt/examples/transcribe_file.py` are clients of the socket and of the
worker pipe [docs/protocol.md](docs/protocol.md) describes; `transcribe_file.py` needs the
worker's `numpy`, which the same venv holds. Ubuntu has no `python` command, and its
`python3` has neither package. On Windows the venv's interpreter is
`.venv\Scripts\python.exe`.

```bash
# audio/mic_server.toml is found the same way
./target/release/mic_server

# what it hears, as segments: each an utterance, or a piece of a long one
.venv/bin/python audio/examples/subscribe.py --seconds 20
.venv/bin/python audio/examples/subscribe.py --list        # enumerate devices, attach to nothing
```

Where each server looks for its TOML, and how any key becomes an `STT_SERVER__…` or
`MIC_SERVER__…` environment variable, is the header of
[stt/stt_server.toml](stt/stt_server.toml) and [audio/mic_server.toml](audio/mic_server.toml).

`Ctrl-C` (or `SIGTERM` / `Ctrl-Break`) ends each session with a close frame, code 1001,
`stt_server` answering a transcription in flight first, then stops the worker or releases
the device, each wait bounded by `SHUTDOWN_GRACE_S`
([why](docs/history.md#two-singletons-and-why-the-servers-are-the-shape-they-are)). A
session still busy when the grace runs out is left open and the log says so; the device
is released all the same, and a worker still transcribing ends with the process.

## The MCP server

`stt_mcp` is `transcribe_file` and `listen` on stdio, as a client of both servers. Its
registration and the notes on it are in
[MCP server in stt/README.md](stt/README.md#mcp-server).

**`listen` records the room**, and a user-scope registration gives it to every session
of that account on the machine. Its bounds are in the module doc of `stt/rust/src/listen.rs`; read them
before registering it.

## STT is CPU-only, by construction

There is no `device` setting and the worker is shown no card.
[STT on the CPU](docs/history.md#stt-on-the-cpu-4-12x-measured-2026-08-02) has the
measurement, and [What not to undo](CONTRIBUTING.md#what-not-to-undo) the tests that hold
it. The defaults were
[measured on a CPU](docs/history.md#the-shipped-model-measured-on-an-accented-speaker-2026-11-11):
`int8`, and `auto`, which loads `medium.en` where the machine answers the longest request
with it in time and a smaller model where it does not
([picked for the machine](docs/history.md#the-default-model-is-picked-for-the-machine-2026-12-02));
[the same section in stt/README.md](stt/README.md#stt-is-cpu-only-by-construction) says
what running on a GPU would change.

## State on disk

`%LOCALAPPDATA%\stt_core\` and `%LOCALAPPDATA%\mic_core\` on Windows;
`$XDG_STATE_HOME/stt_core/` (else `~/.local/state/stt_core/`) and the same for `mic_core`
elsewhere. Each holds a `start.lock`, which a second starter waits on, and the log of a
server a client started. `STT_STATE_DIR` and `MIC_STATE_DIR` move them. Each is private
to its account: on Unix a client starting a server makes the directory owner-only, and
refuses one it cannot, such as one another account owns or a symlink.

No binary here writes audio to disk or keeps a transcript.

## Tests

[Getting a checkout to green](CONTRIBUTING.md#getting-a-checkout-to-green) has the gate:
the commands CI runs, what they need installed, and why the Rust half is one invocation
per feature set. None of them needs a GPU, a microphone or a model.

## Documentation

| | |
|---|---|
| [AGENTS.md](AGENTS.md) | The same tree for a model reading it cold: the two calls that hear, what runs where, and the refusals that look like omissions. |
| [docs/protocol.md](docs/protocol.md) | The two WebSocket sockets and the worker pipe, from the enums that define them, with the versions and what a refusal looks like. |
| [docs/cli.md](docs/cli.md) | The command line: every verb, the JSON object each one answers with, the exit codes and what a cold machine costs. A test holds it to the code. |
| [stt/README.md](stt/README.md) | The speech-to-text module: the server, the MCP tools and their registration, the worker's environment, the Rust API, every knob and where its default came from. |
| [audio/README.md](audio/README.md) | The microphone module: who holds the device, the Rust API, the knobs and the gotchas. |
| [worker_core/README.md](worker_core/README.md) | The Python-subprocess layer: the handshake, the two properties that are easy to lose, the request loop and the read bounds. |
| [server_core/README.md](server_core/README.md) | How a module's server is named, found, started and stopped, and why no child it starts opens a console window. |
| [docs/history.md](docs/history.md) | The dated measurements behind the constants and the decisions that look arbitrary. |
| [docs/release.md](docs/release.md) | What a tag builds, the local equivalent of every line the workflow runs, what the Linux archive needs, the licence gate, and the list to work through before a tag. |
| [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md) | Every dependency and its terms, Rust and Python, and the models'. |
| [CHANGELOG.md](CHANGELOG.md) | Releases. |
| [CONTRIBUTING.md](CONTRIBUTING.md) | Getting a checkout green, what CI checks, the commit style, and what not to undo. |
| [SECURITY.md](SECURITY.md) | The private reporting route, and what is in scope for two unauthenticated servers on loopback. |

## Licence

MIT; see [LICENSE](LICENSE). The Whisper model weights and the Python packages are not
distributed here, and the repository holds neither model; `mic_server` embeds the Silero
VAD model, `silero_vad.onnx`, so the archive a tag builds ships that one.
[THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md) names each one and its terms. What a
microphone records is the responsibility of whoever opens it.
