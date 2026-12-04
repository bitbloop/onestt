# The command line

`onestt` is the third binary of `stt_core`: a command that asks this machine what was
said. It is a client of the two servers, like `stt_mcp`, so it holds no model, links no
capture code, and exits when the answer is printed.

```bash
cargo build --release --features cli --bin onestt --manifest-path stt/rust/Cargo.toml
onestt transcribe /abs/path/speech.wav
```

`stt/rust/src/bin/onestt.rs` reads the arguments and resolves the two servers;
`stt/rust/src/cli.rs` holds what it prints and what it exits with. A test in that module
holds this document to both (last section).

## Commands

| | what it does | what it touches |
|---|---|---|
| `onestt transcribe FILE` | Reads a 16-bit mono WAV and prints what was said. The samples are sent at the rate the file's header states. | The file, and the STT server, starting one if none is listening. No microphone and no audio config. |
| `onestt listen [--seconds N]` | **Records the room** for a bounded window of `--seconds` and prints what was said into it. | The mic server (which opens the microphone for its first subscriber), then the STT server. No audio on disk. |
| `onestt --version` / `--help` | The version of the crate it was built from; the usage text, rendered from the same declaration that parses the command line. `onestt help` prints the same text as `--help`; `-h` is the shorter summary. | Nothing. All of them answer on a machine with no server, no config and no interpreter. |

Every one of them accepts `--json`, anywhere on the line.

### transcribe

The file is read before the server is contacted, so a missing path or an unreadable
format exits 1 at once, before a cold server spends a model load on it. Relative paths
resolve against the working directory and are reported back absolute.

Only a regular file of at most `stt_core::protocol::MAX_PCM_BYTES`, the one frame (one
WebSocket message) a request carries, is read, and on Windows no network share or device
path. Anything else exits 1 with a line naming the path and the rule; a FIFO or a device
is refused before it is opened, so the command never waits on one.

**A recording of a quiet room is an answer.** It prints `(no speech in 2.00s of audio)` and
exits 0, and `--json` says the same with `"speech":false`, a boolean a script can test
without matching wording. A transcription that could not happen exits non-zero.

### listen

**This records the room.** The window is capped at **30 seconds** and floored at 1. A
longer request gets the cap, and the answer says so: `"seconds":30` beside
`"requested":3600`. Another window is another invocation. The other bounds (no device in
this binary, nothing on disk, the attach and detach in `mic_server`'s log) are the
module's, stated once in the module doc of
[stt/rust/src/listen.rs](../stt/rust/src/listen.rs).

A sentence still underway when the window ends gets a bounded grace to finish
(`vad_silence_ms` + 1 s), so `elapsed` can exceed `seconds`. One still going when the
grace runs out is cut there: its words up to that moment are the answer's last line, no
audio after it is transcribed, the answer ends on
`(speech was still underway when the 10s window closed: the line above is what was said until then)`,
and `--json` says `"underway":true`. A mic server built before it could answer for a
sentence in progress gives the note without those words, after waiting up to 0.5 s
more for them.

## `--json`

One JSON object on stdout and nothing else; tracing goes to stderr. The object is the
answer, so it goes to stdout **whether or not the command worked**, and
`onestt transcribe x.wav --json | jq .ok` works when the file is missing too. Without
`--json`, a failure's line goes to stderr.

Every object carries three keys:

| key | |
|---|---|
| `ok` | Was the question answered? The same question the exit code answers. |
| `command` | The verb it was about: `transcribe`, `listen`, `help`, `version`. A command line that could not be read is about `onestt` itself. |
| `text` | The human line verbatim, so `--json` keeps everything the plain form said. |

The other keys are the facts of what happened, and **a fact that does not exist is absent,
not null**: `requested` is there when a window was clamped and not otherwise, and an
answer about a file that could not be read has no `seconds`.

A number in the object is the measurement; the same number in `text` is rounded for a
person.

One line per answer, as it is printed (keys come out alphabetically):

```json
{"command":"transcribe","elapsed":0.64,"ok":true,"path":"C:\\Users\\you\\speech.wav","sample_rate":16000,"seconds":3.38,"speech":true,"text":"The quick brown fox jumps over the lazy dog."}
{"command":"transcribe","elapsed":0.31,"ok":true,"path":"C:\\Users\\you\\quiet.wav","sample_rate":16000,"seconds":2.0,"speech":false,"text":"(no speech in 2.00s of audio)"}
{"command":"listen","elapsed":6.2,"ok":true,"seconds":5.0,"segments":1,"speech":true,"text":"yes, that is the one","underway":false}
{"command":"listen","elapsed":30.0,"ok":true,"requested":3600.0,"seconds":30.0,"segments":0,"speech":false,"text":"(nobody said anything in the 30s window)","underway":false}
{"command":"listen","elapsed":13.1,"ok":true,"seconds":10.0,"segments":1,"speech":true,"text":"and the other thing I wanted to say is\n(speech was still underway when the 10s window closed: the line above is what was said until then)","underway":true}
{"command":"transcribe","error":"C:\\Users\\you\\nope.wav: The system cannot find the file specified. (os error 2)","ok":false,"text":"C:\\Users\\you\\nope.wav: The system cannot find the file specified. (os error 2)"}
{"command":"listen","error":"cannot reach the mic server at ws://127.0.0.1:41772/ws: Connection refused","ok":false,"text":"cannot reach the mic server at ws://127.0.0.1:41772/ws: Connection refused"}
{"command":"onestt","error":"unrecognized subcommand 'nonsense'","ok":false,"text":"unrecognized subcommand 'nonsense'"}
{"command":"version","ok":true,"text":"onestt 1.0.2","version":"1.0.2"}
{"command":"help","ok":true,"text":"Local speech to text over the two servers this repository ships.\n\nBoth verbs hold no model and open no device: …"}
```

Per command, the keys beside the three:

| command | keys |
|---|---|
| `transcribe` | `path` (absolute, as the driver resolved it), `seconds` of audio in the file, `sample_rate` its header declares, `speech` (was there anything to transcribe; `false` is a quiet recording, which is an answer), `elapsed` wall clock for the whole call, including starting a server if there was none |
| `listen` | `seconds`, the window that was listened to; `requested` when the clamp moved it and absent when it did not; `segments` (utterances in the window: 0 is a quiet room when `underway` is false, a number with no words behind it is speech that could not be made out); `speech` (as above); `underway` (somebody was still speaking when the window and its grace ran out; `text` ends on a note saying so, after that sentence's words up to the close, which `segments` counts, where the mic server gave them); `elapsed` for the window plus the transcription after it |
| `version` | `version` |
| `help` | none: the usage text is `text` |
| anything that failed | `error`, the same sentence as `text` |

## Exit codes

The codes split by where the fault is, because that decides what a caller does next.

| code | name | means |
|---|---|---|
| 0 | OK | The question was answered. A quiet recording and a window nobody spoke in are answers: retrying a quiet room gets another quiet room. |
| 1 | FAILED | The request was made and it did not work: a WAV that does not read, a file with no audio in it, a worker that answered an error, every segment of a window failing to transcribe. |
| 2 | USAGE | The command line could not be acted on: an unknown verb, an option missing its value, a blank path. Nothing was opened and nothing was reached. |
| 3 | NO_SERVER | There was no connection to a server: nothing was listening and none could be started, one was there and the handshake did not complete (this client refuses a server whose `ready` it cannot read, and one built from another checkout, whose `ready` declares another protocol version), or the mic server could not open a microphone for `listen`. The message is the failed step's own and says which of the three it was; a microphone that would not open carries the mic server's reason. |

The numbers live in `stt_core::cli::exit`, and a code added there fails the test below
until it has a row here. The list at the end of `onestt --help` is the same table rendered
(`exit::listing`), so the help text and this table name the same codes. Whether a failure
is `1` or `3` is decided by the step that failed, not by the wording of its message.

## A cold machine

The first `transcribe` on a machine where nothing is listening starts `stt_server` (same
executable directory, same config, same module this process resolved) under `start.lock`,
so two commands racing produce one server
([server_core/README.md](../server_core/README.md#the-two-rules-this-crate-exists-to-hold)).
That server loads Whisper on the CPU and then serves every client on the machine, so the
next command is warm. Under the default `stt.model`, `auto`, the load also times the model
against the machine and may step down to a smaller one
([docs/history.md](history.md#the-default-model-is-picked-for-the-machine-2026-12-02)).
[docs/history.md](history.md#the-shipped-model-measured-on-an-accented-speaker-2026-11-11)
has the cold and warm times for `medium.en`.

Those times are with the model already cached and a fast network. faster-whisper asks
huggingface.co for the cached model's revision before it loads, so a first `transcribe`
waits on that request; the same load has measured 9.5 s and 35 s on an earlier machine,
the difference all in that request. No test downloads a model; the weights arrive with the
first real transcription.

A machine that has never run the model downloads it first, inside the server's warmup,
which is read under `WARMUP_READ_TIMEOUT` for that
([docs/history.md](history.md#a-first-model-download-is-read-under-its-own-bound-2026-11-07)
has the sizes and times). Under `auto`, a machine too slow for `medium.en` downloads every
model it tries, up to three, and that bound covers all three. A command asking meanwhile
waits for its answer under its own 120 s. Where the download and the load end inside
that, the command prints the words: on a clean Ubuntu with 8 CPUs, `auto` downloaded the
1530 MB of `medium.en`, kept it and answered the first command in 49 s
([docs/history.md](history.md#every-documented-step-typed-on-a-clean-machine-2026-12-03)).
Where they do not, the command gives up and exits 1 with
`the STT server did not answer within 120s`. The server comes up when the
download ends, transcribes the request that command gave up on, and serves the next one
after it.

Exiting stops nothing. This process owns no worker and no device, and the servers keep
running after it. They hold none of its stdin, stdout or stderr, so a script reading its
output reaches EOF, and a file it was redirected into is closed, when it exits.

Auto-start needs an `stt_server` binary beside `onestt` (and, for `listen`, a
`mic_server` beside it, under the checkout's `target/<profile>/` or named by
`MIC_SERVER_EXE`). Without one, `onestt` warns at startup and the command exits 3 with
`auto-start is disabled`, naming the `cargo run` line that builds and starts the server.
It also needs the worker's interpreter: `stt_server.toml` ships with `python_exe`
commented out, and [README.md](../README.md#install) says how to set it. With none set,
the server it starts refuses and exits, and the command exits 3 with
`the STT server exited before it listened (exit status: 1)` and the path of the server's
log, which holds the reason.

## What holds this document to the code

`the_manual_shows_every_answer_and_every_exit_code`, in `stt/rust/src/cli.rs`. It builds
one answer of every shape the command line can print, reads their keys back with serde,
and requires each object to appear on one line of the JSON block above with every key it
carries. It then requires a row here for every code in `stt_core::cli::exit`'s table. A
key added to an answer and not to this file fails the test.

The test has no feature gate (no Cargo feature it needs to compile), so every
`cargo test -p stt_core` line in
[CONTRIBUTING.md](../CONTRIBUTING.md#getting-a-checkout-to-green) runs it, including the
ones that build no command line.
