# AGENTS.md

For a model reading this tree cold, and for agent tools that look for this file by name
(<https://agents.md/>).

[README.md](README.md) is the introduction and is not repeated here. This file covers what
runs where, what a change must not undo, and the refusals that look like omissions.

## Hearing something

Three ways in, and none of them loads a model in your process.

**Over MCP**, once `stt_mcp` is registered ([The MCP server](README.md#the-mcp-server)):
`transcribe_file` takes the path of a 16-bit mono WAV on this machine, and `listen` an
optional window in seconds, how long it records. Both answer in text only;
[MCP server in stt/README.md](stt/README.md#mcp-server) has the table of both.

**From a shell**, once `onestt` is built ([Install](README.md#install)):

```bash
onestt transcribe /abs/path/speech.wav      # the words, on stdout
onestt listen --seconds 5                   # the same window, the same cap
```

The same two drivers as the two tools. [docs/cli.md](docs/cli.md) is the manual: what goes
to stdout, `--json`, every answer and the exit codes, held to the code by a test.

**Over the socket**, from any language with a WebSocket client. The two examples run in
README.md's Quick start venv with `websockets` added (`.venv/bin/pip install websockets`):

```bash
.venv/bin/python stt/examples/say_transcribe.py speech.wav       # a file, through stt_server
.venv/bin/python audio/examples/subscribe.py --seconds 20        # the microphone, through mic_server
```

Before the first call:

* **The first request on a cold machine is slow.** A Rust client (`onestt`, `stt_mcp`)
  starts the server, which loads Whisper; [A cold machine](docs/cli.md#a-cold-machine) has
  the cost. The two Python examples start nothing: each needs its server running.
* **`listen` records the room**, and a user-scope MCP registration gives it to every
  session of that account on the machine. Its bounds are in the module doc of `stt/rust/src/listen.rs`.
* **An empty transcript is an answer, not a failure**, on every hop (one leg of a request
  between two processes: the worker pipe, the STT socket or an MCP call); an `error` is
  what silence cannot be ([Gotchas](docs/history.md#gotchas)).

## What runs where

| process | what it holds | port |
|---|---|---|
| `stt_server` | one Python subprocess with faster-whisper **on the CPU** | 8771 |
| `mic_server` | the one open input device, and a Silero VAD thread in Rust | 41772 |
| `stt_mcp` | nothing — a client of both, links no capture code, holds no model | stdio |
| `onestt` | nothing — the same client as `stt_mcp`, as a command | stdout |

One microphone means one process opens it; one model means one process holds it
([why](docs/history.md#two-singletons-and-why-the-servers-are-the-shape-they-are)).
Every other program that hears through onestt is a client over a WebSocket.

**There is no GPU here and no setting for one**
([STT on the CPU](docs/history.md#stt-on-the-cpu-4-12x-measured-2026-08-02)).

## Build, test, and what CI runs

[Install](README.md#install) has the build lines, and
[Getting a checkout to green](CONTRIBUTING.md#getting-a-checkout-to-green) the gate CI
runs, its eleven test commands.

**Run the gate as written, never `cargo test --workspace --all-features`.** The same
section says what that command stops checking.

Anything that would open a device is an `example`, not a test.

## The three protocols, one sentence each

* **STT socket** — a `transcribe` header and one binary frame (one WebSocket message) of
  int16 mono PCM in, a `text` frame out.
* **Audio socket** — `subscribe`, then each utterance as a `segment` header and its PCM,
  a long one as consecutive segments.
* **Worker pipe** — JSON lines on stdio: `hello` first, then one request at a time, each
  ending in a `done` with a verdict: `ok`, and the reason when it is false.

[docs/protocol.md](docs/protocol.md) is the one text of them, with their versions and
refusals.

## Where things are

```
stt/          the speech-to-text module: rust/ (crate stt_core) + python/ (the worker)
audio/        the microphone module: rust/ (crate audio_core). No Python at all
worker_core/  how a Python worker is spawned, handshaken and kept alive. No domain in it
server_core/  how a module's server is named, found, started and stopped. No domain in it
docs/         protocol.md (all three wires), cli.md (the command line's manual),
              history.md (the measurements), release.md (what a tag builds)
```

The two cores are **peers** of the domain modules: a domain crate takes the code that
starts a server or a worker from them, never from another domain crate. Calling another
module's server through that module's client is allowed: `stt_core`'s `listen` uses
`audio_core`'s. Both crate docs state it; check a new dependency against it.

## Refusals that look like omissions

Each of these is a decision with a measurement behind it. Adding the missing thing reopens
a defect.

* **No `device` knob, no CUDA path**: no field, key or environment variable for one. The
  tests [What not to undo](CONTRIBUTING.md#what-not-to-undo) lists fail if one appears.
* **No "no torch imported" assertion.** Whether torch imports depends on the install; the
  test asserts no CUDA context
  ([The guardrail that could not fail](docs/history.md#the-guardrail-that-could-not-fail-2026-08-27)).
* **Do not remove the producer `Mutex`/`try_lock` in `mic.rs`.** It is the echo suppression
  ([three removals](docs/history.md#the-microphone-mutex-is-the-echo-suppression-three-removals)).
* **Do not add a `speaker_active` flag to the VAD thread.** It breaks barge-in (a person
  talking while the machine's speaker plays, and being heard), same section; a test fails
  to compile if the parameter comes back.
* **Do not move the VAD loop onto tokio**
  ([OS thread](docs/history.md#the-vad-loop-is-an-os-thread-not-a-tokio-task)).
* **Do not turn the worker's stdin reader into a blocking read**
  ([poll, never block](docs/history.md#the-stdin-reader-must-poll-never-block-2026-09-01)).
* **No local worker or local device in a client.** A client that cannot reach or start a
  server reports it; a local model would be a second model owner on the machine, and a
  local device a second owner of the microphone.
* **`mic_server` does not open the microphone at startup**, and `listen` has no
  "until I say stop". The window's cap is the bound; another window is another tool call,
  visible in the conversation.
* **No fmt gate and no clippy style gate in CI.** This tree's style is its own. The one lint
  that runs, `incompatible_msrv`, flags a standard-library API newer than the published
  MSRV.
* **No diagnostic scanners, debug surfaces or checker scripts added as part of a change.**
  Verification is run, not installed. The tests that exist pin decisions.
* **Do not delete a calibration comment, a dated measurement or a guardrail test to tidy
  up.** They are why the constants have their values. If a sentence reads as noise, state
  the fact better instead.

## If you change something here

[CONTRIBUTING.md](CONTRIBUTING.md#commits) is the full version. The short form: `fix:` or
`feat:`, one lowercase line saying what and why. A comment says why the code is the way it
is, not what the line below does, and points at `docs/history.md` for a measurement
instead of reproducing it.

If you add a claim to a document, either a test reads it or a reader can see it is prose.
Counts in a README come from a run; ports and defaults come from the code that declares
them.
