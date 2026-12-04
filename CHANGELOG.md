# Changelog

Notable changes per release. Dates are ISO; versions follow [semver](https://semver.org).

The three wire protocols are versioned separately, and all three are at 1:
`ready.protocol` on the STT socket, `ready.protocol` on the audio socket and
`hello.protocol` on the worker pipe. [docs/protocol.md](docs/protocol.md) says what each
one guarantees.

## 1.0.2 — 2026-12-04

* `audio_core` runs Silero on `ort` 2.0.0-rc.15 directly, in place of
  `voice_activity_detector` 0.2.1, whose `ort` 2.0.0-rc.10 fails to build on Windows under
  cargo 1.100. The model it embedded, Silero VAD v5.1.2 (MIT), is now
  `audio/rust/src/silero_vad.onnx`, and the runtime is ONNX Runtime 1.31.0 in place of
  1.22.0
  ([docs/history.md](docs/history.md#silero-on-ort-200-rc15-for-cargo-1100s-build-directory-2026-12-04)).
* The Rust floor is 1.92, which `ort` 2.0.0-rc.15 declares. `rust-toolchain.toml` is gone,
  so rustup builds on the toolchain it has.
* On Windows, `audio_core` holds COM for the process before cpal asks for a device. cpal
  0.17 keeps its device enumerator in the COM apartment of the first thread that asks, and
  GitHub's Windows runner crashed the audio tests once that thread had exited
  ([docs/history.md](docs/history.md#cpals-device-enumerator-dies-with-the-first-thread-that-asks-2026-12-04)).

## 1.0.1 — 2026-12-04

* `rust-toolchain.toml` pins the toolchain at 1.99.1. On cargo 1.100 the build step of
  `ort`, which places `DirectML.dll` beside `mic_server`, fails on Windows
  ([docs/history.md](docs/history.md#cargo-1100-breaks-the-ort-build-on-windows-2026-12-04)).
  Only the version changed in the code.

## 1.0.0 — 2026-12-03

The first release, published without a tag: its Windows build fails on cargo 1.100.

Contains:

* `stt_server`: Whisper through faster-whisper, on the CPU, in one Python worker behind a
  WebSocket on loopback.
* The model picked for the machine at each worker start: `stt.model = "auto"`, the
  default, loads the most accurate of `medium.en`, `small.en` and `base` whose predicted
  decode of the longest request fits the 120 s the host (`stt_server`, the Rust side of
  the worker pipe) reads an answer within
  ([docs/history.md](docs/history.md#the-default-model-is-picked-for-the-machine-2026-12-02)).
  `medium.en`, its first, made the fewest errors of five on an accented speaker at about a
  second per utterance
  ([docs/history.md](docs/history.md#the-shipped-model-measured-on-an-accented-speaker-2026-11-11)).
* The worker decodes on one thread per CPU its process may run on, up to the machine's
  physical cores, counted by `psutil` when the model loads, so `taskset` or a container's
  cpuset holds the decode too; faster-whisper's default is four threads on any machine
  ([docs/history.md](docs/history.md#whisper-decodes-on-the-cpus-the-worker-may-run-on-2026-12-02)).
* The worker's warmup is read under its own bound, so a first model download finishes
  instead of being killed and started again from zero. `ManagedWorker::request_within` is
  public for that read
  ([docs/history.md](docs/history.md#a-first-model-download-is-read-under-its-own-bound-2026-11-07)).
* The worker resamples a request at any other rate to 16 kHz through libswresample, the
  resampler the model table was scored through
  ([docs/history.md](docs/history.md#the-worker-resamples-the-way-the-shipped-model-was-scored-2026-12-02)),
  and decodes with faster-whisper's VAD filter on, so a pause in a long request reaches no
  decode window, the 30 s of audio Whisper decodes at once
  ([docs/history.md](docs/history.md#the-decode-skips-the-pauses-in-every-request-2026-12-02)).
* `mic_server`: the one open microphone, Silero VAD on an OS thread, and utterances
  to every subscriber on loopback. The device opens with the first subscriber
  and closes with the last. A device that cannot open at `sample_rate` is resampled
  through a windowed-sinc low-pass that keeps its state from one callback to the next
  ([docs/history.md](docs/history.md#the-microphone-resampler-filters-and-keeps-its-phase-2026-12-02)).
* `stt_mcp`: `transcribe_file` and `listen` over MCP on stdio, a client that holds no
  model and links no capture code.
* `onestt`: `transcribe` and `listen` as a command, with `--json` answers and exit codes
  ([docs/cli.md](docs/cli.md)).
* A `listen` window that closes while somebody is still speaking returns their words up
  to the close and a note that speech was still underway (`underway` in `--json`), never
  a quiet room. The words come from `so_far` on the audio socket, which asks `mic_server`
  for the utterance it is still recording
  ([docs/protocol.md](docs/protocol.md#the-audio-socket)).
* Four crates in one workspace: `stt_core`, `audio_core`, and the two domain-free layers
  under them, packaged as `onestt_server_core` and `onestt_worker_core`. A repository that
  links them by path states `package =` beside the path.
* Three versioned protocols: each `ready` and `hello` carries its version, a client or host
  refuses one it does not speak, a client on either socket also refuses a `ready` it cannot
  read, and every worker answer carries one verdict, the `done` line that ends it,
  carrying `ok` (a `done` without it is read as a failure).
* A client starts a missing server under a `start.lock` in the platform's state directory
  ([State on disk](README.md#state-on-disk)). On Unix it makes the directory owner-only
  first, and refuses one another account owns or a symlink. The server it starts holds
  none of the client's stdin, stdout or stderr, on Windows too, so a caller reading the
  client's output reaches EOF when the client exits
  ([server_core/README.md](server_core/README.md#the-two-rules-this-crate-exists-to-hold)).
* No module root, worker script or config file is looked up in the working directory:
  each is found from the running executable's path or named by a setting. No module root,
  config file or server binary is taken from a directory or file another account owns
  ([server_core/README.md](server_core/README.md#finding-a-module-from-a-working-directory-that-is-nothing-to-do-with-it)).
* Both servers answer a WebSocket handshake carrying `Origin` with 403, so a browser page
  reaches neither the microphone nor the transcriber.
* `stt_server` answers a `sample_rate` outside its range with an `error` frame (one
  WebSocket message) before any worker sees the audio, and takes a message of at most one
  frame, `stt_core::protocol::MAX_PCM_BYTES`
  ([docs/protocol.md](docs/protocol.md#the-stt-socket)).
* `transcribe_file` and `onestt transcribe` read only a regular file within that frame,
  and on Windows no network or device path.
* Each load of a model named by size or Hub id asks huggingface.co for its current
  revision; `HF_HUB_OFFLINE=1` in `stt_server`'s environment stops that request once the
  weights are cached ([SECURITY.md](SECURITY.md#in-scope)).
* `stt_server` refuses to start, before it binds, without an interpreter (`python_exe`),
  without a worker script under its module directory, or on a `stt.sample_rate` outside
  the range it takes on a request. `mic_server` refuses to start, before it binds, on a
  `sample_rate` and `mic_chunk_samples` pair its VAD does not run: 16000 with 512 and
  8000 with 256 are the two it does.
* The three `stt_core` binaries and `mic_server` log without colour when their output is
  not a terminal.
* CI on `ubuntu-latest` and `windows-latest`: the gate commands (the eleven test commands
  of `CONTRIBUTING.md`) on stable, and clippy's `incompatible_msrv` lint, which flags a
  standard-library API newer than the published `rust-version`. `cargo deny` runs when the
  dependency graph changes. A `v*` tag builds one archive per platform
  ([docs/release.md](docs/release.md)).
* MIT, with [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md) naming every Rust crate in
  the lock, the Python packages and the two models. A test fails when a locked crate is
  missing from it, and another when `README.md` names a Rust floor the manifest does not
  declare.
* `CONTRIBUTING.md`, `SECURITY.md`, `CODE_OF_CONDUCT.md`, two issue forms, a pull-request
  template and a `dependabot.yml` for cargo, actions and pip.

Not in this release:

* No crates.io or PyPI package. The install is the repository: `cargo build`,
  `cargo install --path`, or the archive a tag builds.
* No GPU path and no `device` setting, and no local model or local device in any client
  ([Refusals that look like omissions](AGENTS.md#refusals-that-look-like-omissions)).
