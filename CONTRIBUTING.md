# Contributing

## Getting a checkout to green

```bash
cargo test -p onestt_server_core
cargo test -p onestt_worker_core
cargo test -p audio_core
cargo test -p audio_core --features server
cargo test -p audio_core --no-default-features --features client
cargo test -p stt_core --features server
cargo test -p stt_core --features client
cargo test -p stt_core --features mcp
cargo test -p stt_core --features cli
cargo test -p stt_core --features server,client
python -m pytest stt/python worker_core/python
```

Those eleven commands are the gate, and CI runs them. They need a Rust toolchain at or
above the `rust-version` in `Cargo.toml` and the C toolchain it links with; Python 3.12 or
newer as `python` on `PATH`, which the pytest line runs and the Rust suites spawn for their
mock workers; and on Linux the ALSA headers `cpal` compiles against, with `pkg-config` and
the OpenSSL headers `audio_core`'s build uses to download ONNX Runtime. Ubuntu has no
`python` command, so there it is a venv's, activated in the shell that runs the gate:

```bash
sudo apt-get install -y build-essential pkg-config libssl-dev libasound2-dev python3-venv   # Ubuntu
python3 -m venv .venv && . .venv/bin/activate
python -m pip install -r stt/requirements.txt pytest
```

**The suite needs no GPU, no microphone and no model download.** The programs that open a
device or load Whisper are examples (`audio/rust/examples/`, `stt/examples/`), and the
Whisper weights arrive on the first real transcription, never in a test.

**It needs no torch either**: `stt/requirements.txt` resolves none
([the list](THIRD_PARTY_NOTICES.md#python-dependencies-the-stt-worker-only)).
`test_importing_the_stt_worker_creates_no_cuda_context` asserts that importing the worker
creates no CUDA context and sees no card, with torch installed and without it.

There is no `PYTHONPATH` to set. `stt/python/conftest.py` puts the two import roots on
`sys.path`, the same two the server gives the real worker.

The module tests find `stt/` and `audio/` from the test binary's path, as a shipped binary
does, so the build's `target/` has to be inside the checkout: a `CARGO_TARGET_DIR` outside
it fails them.

**Why ten Rust invocations and not `cargo test --workspace --all-features`.** That command
is green and checks less. `--all-features` turns on `audio_core`'s `capture` feature, and
feature unification then puts `cpal` into the `audio_core` that `stt_core` links, so the
rule that `stt_mcp` cannot open a microphone is no longer a link-time fact for that run.
The test that guards the rule reads the manifest, so it stays green and does not report
the difference. One invocation per feature set keeps the rule true.

The tenth, `--features server,client`, is the one that starts the shipped `stt_server`:
`stt/rust/tests/end_to_end_mock.rs` spawns the `stt_server` this build produced, lets it
spawn the mock worker over a real pipe, and reads text back off a real WebSocket. It needs
the server and the client in one test binary, which no single-feature run gives.

## What CI checks

`.github/workflows/ci.yml` runs the commands above on `ubuntu-latest` and
`windows-latest`, plus one clippy invocation:

```bash
cargo clippy --workspace --all-features --all-targets -- -A clippy::all -W clippy::incompatible_msrv -D warnings
```

Every lint but `incompatible_msrv` is off. That one flags a standard-library API newer than
the floor `Cargo.toml` publishes, which a runner on current stable cannot otherwise tell.
No CI step builds on that floor. Clippy comes with rustup's default profile; a minimal
one needs `rustup component add clippy`.

There is no formatting gate. This tree's style is its own.

`.github/workflows/deny.yml` runs `cargo deny check bans licenses sources` when the
dependency graph changes. `.github/workflows/release.yml` runs on a `v*` tag;
[docs/release.md](docs/release.md) has the local equivalent of every line in it.

## Adding a dependency

Two checks, both runnable locally. `cargo-deny` is not part of a Rust toolchain; install it
once, with `cargo install --locked cargo-deny`:

```bash
cargo deny check bans licenses sources
cargo test -p stt_core --features client --test published_promises
```

Every SPDX entry in the `deny.toml` allow-list is required by a crate in the lock, and
cargo-deny reports one nothing needs; a new licence needs an entry naming the crate that
requires it.

The second command fails, naming the crate, when a crate in `Cargo.lock` is missing from
`THIRD_PARTY_NOTICES.md`. A new dependency therefore needs a line in that file's roster,
under `### Every crate in Cargo.lock`, regenerated with the two commands the section above
it names. `published_promises.rs` has no feature gate (no Cargo feature it needs to
compile), so every `stt_core` line of the gate runs it; the `--test` form runs it alone.
[Which half of this file is checked, and by what](THIRD_PARTY_NOTICES.md#which-half-of-this-file-is-checked-and-by-what)
says what each check covers and what is kept by hand.

## Where a test goes

Beside the code it checks: Rust unit tests are `#[cfg(test)]` in the module, and Python
tests are `test_*.py` next to the module. `server_core/rust/tests/`,
`worker_core/rust/tests/`, `stt/rust/tests/` and `audio/rust/tests/` hold what needs a
process, a file or a socket: `shutdown_signal.rs` signals its own process,
`caller_stdio.rs` starts itself as a client and as the server that client starts,
`crash_recovery.rs`, `read_bounds.rs` and `spawn_env.rs` drive mock workers that are real
subprocesses, `end_to_end_mock.rs` starts the shipped `stt_server`, `mic_server_log.rs`
starts the shipped `mic_server` and reads its log, and `published_promises.rs` reads files
at the repository root.

**Three documents are held to the code by a test.** `README.md`'s Rust version is checked
against `Cargo.toml`'s, `THIRD_PARTY_NOTICES.md`'s roster against `Cargo.lock`, and
`docs/cli.md`'s answers and exit codes against `stt/rust/src/cli.rs`. A test parses each
shipped TOML, `stt/stt_server.toml` and `audio/mic_server.toml`, too. If a change makes
one of them fail, fix the document.

**A guardrail must not report through a channel its subject controls.**
[The guardrail that could not fail](docs/history.md#the-guardrail-that-could-not-fail-2026-08-27)
is why; read it before writing a test that asks a subprocess a question.

## Commits

* `fix:` for almost everything, `feat:` for something new.
* One lowercase line, technical, saying what changed and why. A body only when one line
  cannot carry it.
* No marketing language and no justification padding. Match `git log`.

Comments carry the reason, not the narration: why the code is the way it is, the decision
behind it, the failure it avoids, what was measured. A comment that restates the line below
it should go, and a long measurement belongs in `docs/history.md` with a pointer beside the
code. The calibration comments in `SttConfig` and `AudioConfig` and in the guardrail tests
carry measured numbers from bad transcripts and echo, and they stay.

Line endings are LF in the repository and on checkout (`.gitattributes`), whatever
`core.autocrlf` says. A test that hashed a rendered line once failed on a CRLF checkout
of byte-identical source.

## Before you open a pull request

Run the gate commands and paste what they printed into the description;
`.github/PULL_REQUEST_TEMPLATE.md` asks for that.

If the change touches the microphone, the VAD timing, or a Whisper model or compute type,
say so. CI has no device and cannot judge audio, so a person has to listen to the result;
the examples under `audio/rust/examples/` and `stt/examples/` are how.

## What not to undo

Each of these is a decision with a measurement behind it; a pull request that adds the
missing thing reopens a defect. Argue for a change in an issue, not silently in a patch.
[docs/history.md](docs/history.md) has the dates and numbers; this list is the short form,
with the tests that hold each one.

* **STT runs on the CPU and there is no knob to change that.** No `device` field in
  `SttConfig`, none in the worker's environment, and a compute-type table that lists only
  CPU quantizations;
  [STT on the CPU](docs/history.md#stt-on-the-cpu-4-12x-measured-2026-08-02) is why. These
  are the tests that hold it, and this is the only list of them:
  * `the_shipped_defaults_are_the_cpu_shaped_ones` — `stt/rust/src/config.rs`
  * `the_default_quantization_is_a_cpu_one` — `stt/rust/src/config.rs`
  * `the_worker_is_given_no_device_and_cannot_see_a_card` — `stt/rust/src/host.rs`
  * `test_importing_the_stt_worker_creates_no_cuda_context` — `stt/python/test_worker_stt.py`
  * `test_the_environment_contract_names_no_device` — same file
  * `test_a_half_precision_quantization_is_coerced_not_honoured` — same file
  * `test_anything_the_cpu_cannot_run_falls_back_to_int8` — same file
  * `test_every_compute_type_offered_is_a_cpu_type` — same file
  * `test_the_only_device_this_module_names_is_the_cpu` — same file
  * `test_the_example_blanks_the_gpu_out_of_the_worker_as_the_host_does` — same file
* **Of the four binaries, `mic_server` alone links `cpal`.** A subscriber depends on
  `audio_core` with `default-features = false`, so a client cannot open a device.
  `no_binary_here_can_link_a_microphone` (`stt/rust/src/listen.rs`) checks the dependency
  line and the `mcp` and `cli` feature lines that reach it, and the per-feature
  invocations above keep it a link-time fact.
* **The ring-buffer producer `Mutex` in `mic.rs` stays.** It is the echo suppression;
  [The microphone Mutex is the echo suppression](docs/history.md#the-microphone-mutex-is-the-echo-suppression-three-removals)
  has the three removals.
* **The VAD thread takes no "speaker is active" flag.** It breaks barge-in, a person
  talking while the machine's speaker plays and being heard; same section.
* **The VAD loop is a plain OS thread, not an async task**
  ([why](docs/history.md#the-vad-loop-is-an-os-thread-not-a-tokio-task)).
* **The worker's stdin reader polls and never blocks in a read**
  ([why](docs/history.md#the-stdin-reader-must-poll-never-block-2026-09-01)).
* **There is no compiled default interpreter.** `stt_server` refuses to start, before the
  bind, naming `python_exe` and `STT_SERVER__PYTHON_EXE`, and refuses a missing worker
  script the same way, naming `module_dir`
  ([why](docs/history.md#the-interpreter-that-resolved-to-the-wrong-python-2026-08-27)).
* **A public item of the two core crates is API even where this tree does not call it.**
  `ManagedWorker::active_worker`, `PythonWorker::read_line_cancellable` and
  `timing::stamp_request` are for callers that stream or mint their own turns (a turn is
  the id a client mints for its requests, which finds their lines in several processes'
  logs);
  `worker_core/rust/tests/cancel.rs` and the `timing` tests cover them.
* **No formatting gate**, above.

## Conduct

[CODE_OF_CONDUCT.md](CODE_OF_CONDUCT.md). Security issues do not go in an issue;
[SECURITY.md](SECURITY.md) has the route.
