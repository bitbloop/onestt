# How it got this way

The manuals say what the code does. This file records the measurements behind it: the
constants that look arbitrary, and the code that looks removable and was put back each time
it was removed.

Nothing in this file is a contract. `README.md`, `docs/protocol.md`, `docs/cli.md` and the
four module READMEs are; where this file disagrees with one of them, that one is right.

---

## The microphone Mutex is the echo suppression (three removals)

`mic.rs` pushes captured samples into a lock-free SPSC ring from inside the cpal callback,
and takes a `Mutex` to get `&mut` to the producer, with `try_lock()`, so a contended push
drops the frame (here the buffer of samples one callback was handed, not the VAD's
512-sample frame below) instead of waiting.

A single-producer ring whose critical section is a memcpy looks as if it needs no lock. The
lock has been removed **three separate times, and each time the result was 100% echo**: the
speakers came back through the microphone, every time, on the same machine.

The dropped frames are the ones the callback could not deliver on schedule, which is the
audio the machine's own output is loudest in. This was found by removing the lock, not
designed. `a_mutex_guarded_producer_takes_try_lock_and_push` in `mic.rs` shows the
callback's `try_lock` and `push_slice` on a guarded producer and does not reach
`MicCapture::start`.

The same episode from the other side: **the VAD thread takes no `speaker_active` flag.**
Gating voice detection on "are we speaking right now" is the obvious echo fix, and it broke
interruption (barge-in: a person talking while the machine's speaker plays, and being
heard) in every configuration tried. `vad_thread_start_takes_no_speaker_flag` fails to
compile if the parameter is added.

## The VAD loop is an OS thread, not a tokio task

512 samples at 16 kHz is a 32 ms loop, and a tokio worker's cooperative scheduling puts
*audible* jitter into it: a first syllable clipped, or a pause the detector mistook for an
ending. The loop runs on a dedicated `std::thread`.

`RustVad` also wraps an ONNX Runtime session, which `ort` declares `Send` and `Sync`, so
the type system would let a tokio task hold it; one thread owns it for the jitter alone
([measured 2026-12-02](#a-silero-frame-costs-about-50-us-2026-12-02)).

## Pre-roll: ~800 ms, because Silero is late by design

Silero reports a frame (the 512 samples of one step of the VAD loop above) as speech only
once the frame is *mostly* speech, so the start of the first word is gone by the time a
recording starts. A lower threshold would turn keyboard noise into utterances. Instead, a
ring of the last 25 frames (~800 ms), the pre-roll, is snapshotted at onset and prepended
to the segment (an utterance's audio as `mic_server` sends it on the audio socket, a long
one split into several). Without it, "recording" arrives as "cording".

## `vad_silence_ms`: 1500 in the module, 2300 on one desk

The end-of-utterance wait is how long a silence must last before the server decides a
person has finished. The module runs at 1500 ms, and the shipped `audio/mic_server.toml`
overrides nothing.

2300 ms is what one speaker needed to stop being cut off mid-sentence. That is a tuning
for a person, not a recalibration of the module, so the config file carries it as a
commented example with the reason beside it, and a fresh checkout runs the calibrated 1500.

## STT on the CPU: 4-12x, measured 2026-08-02

`faster-whisper` runs on CTranslate2, not torch, so memory it takes on a GPU sits
*outside* the allocator of whatever else is on that card. A neighbour that cannot grow its
own pool does not fail cleanly: it spills to host RAM (the main memory of the machine the
card is in) over PCIe and runs **4-12x slow for its whole process lifetime**. Measured on
2026-08-02, on an 8 GB consumer card shared with a speech-synthesis model: the log showed a
pre-synthesis line reporting 0 MB free, and the voice got slower and stayed slower until
the process was restarted.

The CPU pin is in the code: there is no `device` field on `SttConfig`, no `device` key in
the TOML, `TranscriberConfig` takes none (passing one is a `TypeError`), `transcriber.py`
pins `_DEVICE = "cpu"` and checks the placement after the model loads, and the host (the
Rust side of the pipe to the Python worker) hands the worker `CUDA_VISIBLE_DEVICES=""`.
Tests in Rust and in Python fail if any of that is undone;
[CONTRIBUTING.md](../CONTRIBUTING.md#what-not-to-undo) names them and is the one place they
are counted.

The cost on that day: `base`, the model shipped from 2026-08-02, took a few hundred
milliseconds on a CPU for the short utterances this hears, against a neighbour four times
slower for as long as it ran. The model shipped since 2026-11-11 takes about a second
([its section](#the-shipped-model-measured-on-an-accented-speaker-2026-11-11)). There is no
option for a machine with GPU memory to spare.

## The guardrail that could not fail (2026-08-27)

The first version of `test_importing_the_stt_worker_creates_no_cuda_context`, in
`stt/python/test_worker_stt.py`, asserted "no torch in `sys.modules`" after importing the
worker. It passed for months, and **it could never have failed**, for two independent
reasons, both measured on 2026-08-27:

1. **It reported through a channel its own subject controls.** `worker_proto` rebinds
   `sys.stdout` to stderr at import, so a model loader's progress bar cannot corrupt the
   JSON protocol channel. The test spawned a child that imported the worker, and with it
   `worker_proto`, and then asserted on the child's `proc.stdout`, which was empty whatever
   the child found. Adding a real `import torch` to `transcriber.py` left the suite green.
2. **The claim was false anyway.** torch arrives transitively:
   `faster_whisper` → `ctranslate2` → `specs.attention_spec` → `common_spec` → `model_spec`
   does `import torch`, and 691 torch modules were measured on the machine the test was
   written on.

The rule from this is one sentence: **a guardrail must not report through a channel its
subject controls.** [The worker pipe's rules](protocol.md#the-rules) state it with the
rebind. The test now answers in a temp file, and it asserts what an import does not undo,
no CUDA context: `torch.cuda.is_initialized()` false, `device_count` zero.

A second correction followed on 2026-09-05: whether torch is importable at all depends on
the *environment*, not on this worker. An install from `stt/requirements.txt` alone has no
torch (0 modules, `import torch` raises); an install with torch beside it reports 691. Both
are real installs of this worker, so the test asserts against what the environment has,
not against a fixed number.

## The interpreter that resolved to the wrong Python (2026-08-27)

`python_exe` had a compiled default naming one conda environment on one machine. A launcher
started the server, its PATH was not the shell's, `python` resolved to a base miniconda
install, and the worker died at its first import while **the server kept answering**. A
caller was told the module was up, and every transcript came back empty.

So the interpreter is a setting with no default, and the refusal happens *before the port
is bound*: a server that cannot spawn a worker has nothing to answer with, and a refusal
after the socket opens is the same silent failure. The message names the two places the
value can be set and nothing else; the choice is the operator's (the person who runs the
servers on a machine).

The same episode is why `hello` exists on the worker pipe (below): a broken environment
and a worker of the wrong generation look the same from the host until the worker says who
it is.

## The stdin reader must poll, never block (2026-09-01)

The obvious way to read a worker's stdin while a handler runs is a thread parked in
`for line in sys.stdin`. It deadlocks the worker; this was measured.

With a thread blocked in `read()` on the stdin pipe, the main thread's import of a model
library **never returned** from loading numpy's `_multiarray_umath` DLL: a faulthandler
stack 90 seconds in, zero CPU, disk idle. The same import with no reader took 15.7 s. A raw
`os.read` blocks the same way. Whatever Windows holds across a pending `ReadFile` on that
pipe, a DLL load wants too. Every worker here loads its model lazily on a handler, so the
first warmup after that thread existed hung past the host's 300 s bound and cost the
singleton its worker twice in a row: the pool restarted it into the same hang.

So the pipe is polled: ask how many bytes are waiting (`PeekNamedPipe` on Windows, `select`
elsewhere), read exactly those, sleep 20 ms when there are none. The thread waits in
`sleep`, never in `ReadFile`.

## One `hello`, one verdict

A verdict is the `done` line that ends every answer on the worker pipe, carrying `ok`; the
host reads a `done` with no `ok` as a failure.

Before the handshake, the worker pipe had two conventions: `stt_warmup` answered
`{"ok": true}`, and `transcribe` answered a bare `{"text": …}` with an `error` field for the
one case that had to be told apart from silence. A host read the outcome differently per
request, with `unwrap_or(false)` and `unwrap_or_default()` deciding what a missing field
meant, and a missing field is what a worker of the wrong generation produces.

Requiring a verdict on every line is safe only once the wrong generation is refused before
it answers anything, which is what the `hello` handshake does. It is written before the
heavy import for the same reason the interpreter check happens before the bind: the
expensive step must not sit between a fault and its report.

## Two singletons, and why the servers are the shape they are

One process opens the microphone, because when two processes open one input device, on
Windows the loser can get *silence*, not an error, and the only report is "the microphone
stopped working".

One process holds the STT model, because N clients each holding an interpreter and a model
is N times the memory for a short, bursty workload. `stt_mcp` makes it concrete: every open
editor session would otherwise load a Whisper of its own.

So both servers are auto-started by their clients under a `start.lock`
([server_core/README.md](../server_core/README.md#the-two-rules-this-crate-exists-to-hold)),
`stt_server` binds before it warms the model (a client that connects during a model load
waits on the worker, not on connection-refused) and `mic_server` has nothing to warm before
it binds, and both bound each wait of their shutdown at `SHUTDOWN_GRACE_S`, 10 seconds,
so a client that stopped reading cannot keep the service, or the device, open after a stop
request.

`mic_server` does **not** open the microphone at startup. An idle server holds a socket
and nothing else: no recording light, no device held against another application. The
device opens with the first subscriber and closes with the last, so the attach and detach
lines in its log show who was listening and for how long.

## What the core crates replaced

`server_core` holds code each module once carried for itself: about 120 lines of bring-up
(here a client reaching its server: probe it, else start it under `start.lock`, else wait
for whoever holds the lock) in each of `stt_core::client` and `audio_core::client`, about
75 lines of module-root probing in each `host.rs`. With the module names normalised away,
stt's copy and audio's were 99 lines identical out of 100. `worker_core` came out of a
domain crate when a second domain crate needed a worker.

The console-hiding scan in `server_core/rust/src/spawn.rs` found two test harnesses
spawning without hiding the console on its first run. It counted 2 spawn sites on
2026-09-03 and 3 on 2026-09-06: `bootstrap.rs`, `worker.rs` and
`stt/rust/tests/end_to_end_mock.rs`.

## Port 41772, after 8772 was taken (2026-09-05)

`mic_server` listened on 8772 until 2026-09-05, when an unrelated Python process held
that port and the server could not bind. It moved to 41772: out of the 8000s, where
development tools listen, and below 49152, where the Windows ephemeral range starts and an
outgoing socket can take the number first. `stt_server` stayed on 8771. The number is
`SERVER_ID` in `audio/rust/src/config.rs`.

## Whisper decodes on every physical core, measured 2026-11-07

The worker used to pass no thread count, and faster-whisper's 0 means four threads whatever
the machine has. From this day it passed the machine's physical cores,
`psutil.cpu_count(logical=False)`, and the logical CPU count where psutil cannot tell,
until it counted the CPUs its process may run on (section Whisper decodes on the CPUs the
worker may run on (2026-12-02)).

Measured on a Ryzen 9 9900X (12 cores, 24 threads) with `large-v3-turbo` at `int8`, through
`Transcriber` itself: the worker's decode options, beam 5 and the gate (`stt_gating.py`'s
filter, which drops the text Whisper hallucinates by its confidence metrics), on the
first 5 s of a 16 kHz recording. Each cell is its own process and the median of five warm
calls, with under one CPU of other load on the host (the machine measured):

| threads | 4 (the old default) | 8 | 12 (physical cores) | 24 (logical CPUs) |
|---|---|---|---|---|
| ms | 1971 | 1540 | 1368 | 1499, 1506 |

With about one to nine CPUs busy elsewhere, the same cells read 2005-2275, 1565-1983,
1475-1954 and 1556-2015 ms. Run side by side, 24 threads beat four in every pair: by 19-26%
with up to four CPUs busy elsewhere, by 5-12% with nine. They trailed 12 in 10 of 11 pairs,
by 1-10%; the eleventh 12-thread run had nine CPUs busy beside it. One CPU spinning beside
the run slowed 24 threads by 2% and 12 by 5%, so the gap is not outside load stalling one
of 24 threads; it is consistent with two decode threads sharing each core. The day's first
sweep, against faster-whisper directly, had four at 2008, eight at 1418, 12 at 1422 and 24
at 1417 ms; its other five large-v3-turbo cells (the 2 and 11 s clips at beam 5, all three
at beam 1) had 24 behind 12, and single passes from separate sessions on this host differ
by up to 9%. With the physical count in the worker, three runs of the shipped path read
1400-1483 ms, alternated with two at 24 threads reading 1510 and 1566 ms, one to two CPUs
busy elsewhere.

Four was one library's constant, and the knee of this curve is one CPU's, so the count is
read from the machine rather than set. CTranslate2's own guidance is not to run more
threads than physical cores (<https://opennmt.net/CTranslate2/performance.html>), and the
physical count is the fastest cell above. Python's standard library counts logical CPUs
only, so the count comes from `psutil`, a worker dependency for this one call that brings
no dependency of its own. `base`, shipped on this day, moves less: 177 ms at four threads,
155 ms at 12.

A non-zero thread count overrides `OMP_NUM_THREADS` (faster-whisper documents it), so that
variable no longer reaches the decode.

## A first model download is read under its own bound (2026-11-07)

The warmup loads the model, and on a machine that has never run it the load starts with the
download. Its answer was read under the generic 120 s like every other worker answer, and a
timeout there kills the worker, starts another and asks again under the same 120 s.
huggingface_hub 2.4.0 downloads into a temporary file named for the process and resumes
none, so the retry starts over, and `bring_up`, the host's start of a worker (spawn it,
read its `hello`, warm the model), gives up after it.

Measured with `large-v3-turbo` on an empty `HF_HOME`, the server and its worker in an
Ubuntu 24.04 container on an 8-CPU virtual machine of the 9900X host, unauthenticated
against huggingface.co. The server as it was: `Worker read timed out after 120s`, the
retry, the same line at 240 s, then `[Start] STT unavailable: worker timeout`. The cache
held two empty `.incomplete` files of the one weights blob, with different suffixes, and
4.4 MB in all. In the run that finished, the cache stayed at 4 MB for the first 120 s and
then grew in steps of 80 to 640 MB, so 120 s of a download leaves nothing of the weights
on disk. With the warmup read under 900 s, the 1,617,884,929 bytes of `model.bin` arrived
in 310.8 s and the server logged `[Start] ready in 315.8s`; a second cold start read
`ready in 319.6s`.

Earlier the same day, faster-whisper's own `download_model` on this host took 50.5 s for
`base` (148 MB), 156.9 s for `small.en` (486 MB), 415.2 s for `medium.en` (1530 MB),
585.8 s for `distil-large-v3.5` (1516 MB) and 533.3 s for `large-v3-turbo` (1622 MB). 900 s
is the slowest of those and half again. The warmup answers with one line, so the bound is
the whole warmup's. A transcription stays on the generic 120 s, which is what catches a
wedged worker.

A client keeps its own 120 s for an answer. One asking during that download gave up at
120 s with `the STT server did not answer within 120s`; its request stayed queued on the
worker and was transcribed once the model was up, 317.6 s after it arrived, and the next
client's request waited behind it.

## The shipped model, measured on an accented speaker (2026-11-11)

`base` shipped from 2026-08-02 on a latency nobody had measured against a larger model. Its
replacement was picked on recordings of one speaker with accented English, scored
through the worker's own decode path.

**The set.** 39 utterances read from a prompt list in one take and cut into one file per
line: 153.4 s of speech, clips of 2.4 to 5.7 s, 375 reference words, 18 utterances
opening with a wake word. Recorded at 48 kHz stereo and decoded to 16 kHz mono by
faster-whisper's `decode_audio`. The recordings and their text stay outside this repository.

**The measure.** Each model in a process of its own, through `Transcriber` with `int8`,
`language="en"`, the worker's decode options and the gate, on the 9900X's 12 physical
cores. One normalizer for every model: lowercase, hyphens to spaces, punctuation and
apostrophes stripped, whitespace collapsed. WER is errors summed over reference words
summed (`jiwer`); wake-word recall is the share of the 18 whose transcript holds the
wake word. No transcript came back empty.

| model | WER | errors (S/D/I) | wake word | median | max | load |
|---|---|---|---|---|---|---|
| `base` | 7.73% | 29 (18/6/5) | 18/18 | 174 ms | 240 ms | 0.95 s |
| `small.en` | 5.07% | 19 (12/6/1) | 17/18 | 409 ms | 466 ms | 0.80 s |
| `medium.en` | 4.27% | 16 (9/6/1) | 18/18 | 1036 ms | 1133 ms | 1.45 s |
| `distil-large-v3.5` | 4.53% | 17 (11/5/1) | 18/18 | 1297 ms | 1416 ms | 1.58 s |
| `large-v3-turbo` | 4.80% | 18 (11/5/2) | 18/18 | 1372 ms | 1449 ms | 1.79 s |

**The rule, set before the run.** The lowest WER sets the bar, and every model within one
percentage point of it, under four words of this set, counts as equal. Among those the
highest wake-word recall wins, and a tie there goes to the lowest median latency. Four
models are inside the band; `small.en` missed the wake word once, and of the other three
`medium.en` is the fastest. A second process of `medium.en` wrote the same 39 transcripts,
and so did a third over the tree that ships it.

**What the errors are.** 14 errors, on 12 utterances, are common to all five models: the
same word in every transcript, which is most likely what was said, and two contractions
the normalizer counts as two words each. Above that floor `base` makes 15 errors,
`small.en` 5, `large-v3-turbo` 4, `distil-large-v3.5` 3 and `medium.en` 2. Eight of
`base`'s are names a person says to a voice assistant: a game engine and a
programming language, which the four larger models write correctly, and a model runner,
which only `medium.en` writes correctly both times. `medium.en`,
`distil-large-v3.5` and `large-v3-turbo` are one and two errors apart, inside the band: the
rule picks `medium.en` on latency, and the set does not show it hearing better than the
two large encoders. The GPU configuration `base` replaced on 2026-08-02 ran
`large-v3-turbo`.

**The price.** A turn's decode (a turn is one spoken request, under the id a client mints
for its requests, which lets the logs of several processes read as one) goes from 174 ms
to about a second at the median. Resident memory after load goes from 192 MB to 914 MB,
and a live worker held 1.3 GB after a few transcriptions; the first download is the
1530 MB of the section above. Through `onestt transcribe` on a 5 s recording, in an 8-CPU
virtual machine on the same host, the server was ready in 4.4 to 8.0 s over four starts,
and the command took 6.3 and 7.2 s cold and 1.40-1.48 s warm. The warm figure is the
decode: 1.35-1.43 s in-process in the same machine.

## The stdin reader takes what is waiting, not one byte (2026-11-11)

Outside Windows, `_bytes_waiting` in `worker_proto.py` answered 1 whenever `select` said
the pipe was readable, so `_stdin_lines` read a request one byte per poll and grew its
buffer a byte at a time. A transcription request is one line of base64 float32, about
427 KB for 5 s of audio. In an 8-CPU Linux virtual machine on the 9900X, the reader alone
took 0.50 s for a 100 KB line, 6.44 s for 427 KB and 24.08 s for 939 KB (measured
2026-11-07, no model loaded). Through `onestt transcribe` on a 5 s recording with
`medium.en`, the command took 10.9 and 14.4 s cold and 6.5 s warm, where the decode alone
is about 1.4 s.

It now answers the count `FIONREAD` reports, and the reader reads that much at once. The
same lines read in under 10 ms each, and the same command took 6.3 and 7.2 s cold and
1.40-1.48 s warm. The reader still polls and never blocks in a read. Windows already had
the count from `PeekNamedPipe`.

## The worker resamples the way the shipped model was scored (2026-12-02)

The model table of 2026-11-11 was scored on clips faster-whisper's `decode_audio` brought
to 16 kHz through libswresample. The worker resampled any other rate with `np.interp` over
`np.linspace(0, len(audio), new_length)`: linear interpolation with no low-pass, on a grid
ending one sample past the input. A client posting 48 kHz, the rate a browser records at,
reached the model through a path nothing had scored. The worker now makes the call
`decode_audio` makes, `av.AudioResampler(format="s16", layout="mono", rate=16000)` over
the request's int16 samples, flushed with `None`; a 16 kHz request is not touched.

Measured on the 9900X, on the accented speaker's take at 48 kHz and the 39 clips cut from
it, through `Transcriber` with the worker's decode options and the gate:

| model | errors on the 39 clips through `np.interp` | through libswresample |
|---|---|---|
| `base` | 26 | 29 |
| `small.en` | 19 | 19 |
| `medium.en` | 16 | 16 |

So on this recording the resampler moves no error for the two larger models, and `base`
made three more through libswresample. What changed is the signal: against libswresample
over the whole 368 s take, `np.interp`'s error was -18.3 dB of the signal at 0-2 kHz,
-6.0 dB at 2-4, -1.2 dB at 4-6 and +1.8 dB at 6-8 kHz, best aligned one sample late. In
Whisper's top band the error was larger than the speech; the take holds 1.4% of its energy
above 8 kHz, which interpolation with no filter folds into that band. After the change, the
39 clips posted at 48 kHz through `Transcriber.transcribe` with `medium.en` made 16 errors
(9/6/1), the table's row, with the same 39 transcripts as the clips resampled before they
reached the worker.

The resample of a 174.8 s request at 48 kHz, the longest piece overlord posts (overlord is
the operator's own dictation client of `stt_server`), takes 58 to 62 ms in a worker holding
`medium.en`, and of a 5 s one 7 to 9 ms, with a load average of 9 to 14 on the host; 4 ms
of each is a `gc.collect()`. `decode_audio` deletes its resampler and collects
(<https://github.com/SYSTRAN/faster-whisper/issues/390>), and the worker does the same:
without it, a process resampling 10 s requests grew from 51 MiB to 496 MiB in 50 requests
and stood between 478 and 691 MiB up to 400, and with it a worker holding `medium.en`
stayed at 908 MiB over 300.

One frame of the whole request (a single PyAV `AudioFrame` holding all of its samples) and
`decode_audio`'s 500000-sample frame groups give the same samples, at 8, 22.05, 44.1, 48
and 192 kHz and from 0.3 to 40 s.
`test_a_request_is_resampled_as_decode_audio_resamples_a_file` in
`stt/python/test_worker_stt.py` holds `_resample` equal to `decode_audio` of the same
samples written as a WAV, at 48 and 44.1 kHz, over 12 s; with `np.interp` back in its
place, every sample differs. faster-whisper 1.2.1's `decode_audio` passes `metadata_errors`
to `av.open`, which PyAV 19.0.2 refuses with a `TypeError`, so the test drops that keyword;
it governs how container metadata is read, not the samples. The worker hands the model an
array and never calls `decode_audio`.

## The decode skips the pauses in every request (2026-12-02)

The worker decoded with `vad_filter=False`, on the claim that `mic_server`'s VAD had
already cut the speech. That holds for `listen`, which posts one request per segment. A
socket client's request carries every pause the speaker made: overlord posts dictation as
48 kHz pieces of up to 8,388,608 samples, 174.8 s, each closed at the quietest 128-sample
block of its second half. Whisper walks such a request in 30 s windows, and nothing had
measured what a window over a pause writes.

**The sets.** The accented speaker's take of the section above: 368.3 s at 48 kHz, the 39
prompts and a first reading of prompt 18 before the one kept as its clip, pauses of 2.2 to
10.2 s between them, and a 36.9 s tail of room tone with sounds up to -25 dBFS in which
faster-whisper's VAD finds no speech. Three sets, the two takes cut into pieces the way
overlord cuts a capture:

* *as recorded*: the take, in pieces of 171.7, 127.7 and 68.9 s.
* *paused*: the take with every pause between prompts lengthened to 31-60 s (median
  44.8 s), past one decode window, and a pause of 1.5, 3 or 6 s cut into every prompt at
  the quietest word boundary inside its sentence, -36.8 dBFS or below where speech has a
  median of -20.8 dBFS per 10 ms; after the wake word in the two prompts whose other
  boundaries are all connected speech. Every inserted pause is the take's own tail.
  2085.2 s, in 17 pieces of 90.8 to 168.1 s.
* *clips*: the 39 clips at 48 kHz, 2.4 to 5.7 s, the length of a `listen` segment.

Each take is scored against the prompts with prompt 18 twice, 385 words; the clips against
375. The normalizer is the section above's, and so are the names: the wake word (18 in each
set), the model runner (2), the game engine (2) and the programming language (1).

**The measure.** `medium.en` at `int8` through `Transcriber.transcribe`, the request at
48 kHz, so the resample, the decode options and the gate are the worker's. The one
difference between the rows of a set is `vad_filter`, on at faster-whisper 1.2.1's default
`VadOptions` (threshold 0.5, speech ends after 2000 ms of silence, 400 ms of padding). 12
threads on the 9900X, with a load average of 12 to 45 from other processes and 10 GB of the
host's swap in use, so the decode times are contended; the errors are not.

| set | `vad_filter` | errors (S/D/I) | WER | names | encoder passes | windows the gate dropped | decode |
|---|---|---|---|---|---|---|---|
| clips | off | 16 (9/6/1) | 4.27% | 23/23 | 39 | 0 | median 1490 ms |
| clips | on | 16 (9/6/1) | 4.27% | 23/23 | 39 | 0 | median 1507 ms |
| as recorded | off | 25 (10/6/9) | 6.49% | 23/23 | 17 | 0 | 32.8 s |
| as recorded | on | 15 (7/6/2) | 3.90% | 23/23 | 8 | 0 | 21.6 s |
| paused | off | 37 (14/13/10) | 9.61% | 20/23 | 87 | 10 | 100.1 s |
| paused | on | 16 (10/5/1) | 4.16% | 22/23 | 17 | 0 | 29.8 s |

**The rule, set before the run.** The long set is both takes, 770 words. The filter goes
on for every request when its errors there are fewer than the shipped options' by more
than the one percentage point the section above counts as equal, and its errors on the
clips stay inside that point of the shipped figure; on only for a request longer than one
decode window when it wins on the long set and not on the clips; otherwise the options
stay. The long set: 62 errors off, 31 on, 4.0 points apart. The clips: 16 and 16, the same
39 transcripts. The filter is on for every request.

**What the filter took away.** With it off, the as-recorded take's window over the 4.8 s
pause between prompts 16 and 17 wrote "I'm going to go back to the server." and the gate
kept it. On the paused take the gate dropped 10 windows: six of thanks and an echoed "day."
nobody said, a lone "The", and two that held words that were said, because faster-whisper
reports the three metrics once per window and a window that is mostly pause reads as
silence: the wake word of prompt 06, alone before its inserted pause (no_speech_prob 0.66),
and the first five words of prompt 23 (0.67). In every window of every run here, the
segments of one window (Whisper's output, a piece of text each, not the audio socket's
segments) carried one set of the three metrics. With the filter on, the gate dropped
nothing.

Where overlord cuts decides what the windows hold. The same take, cut by hand in mid-pause
at 116.6 and 291.0 s, scores 15 (8/6/1) with the filter off and 15 (8/6/1) with it on; the
cut overlord makes moved the filter-off figure to 25 and left the filter-on one at 15.

**The price.** On the clips, none: one encoder pass each, the same transcripts, and medians
within the contention. Silero's model loads at the first request, 71 ms. The filter kept
208.1 of the paused take's 2085.2 s and 177.4 of the as-recorded take's 368.3 s, for 17
encoder passes against 87 and 8 against 17. A request that is all silence reaches no
encoder pass and answers "": 40 s of zeros and the take's tail did. The warmup decodes a
second of silence to warm the encoder, so it keeps the filter off.

**What the sets do not hold.** Read prompts from one speaker, with the pauses spliced in
from room tone: no spontaneous speech, no filled pause ("um"), no restarted word, and no
pause past 60 s. A recording of real dictation would test what this cannot. The take, the
spliced take and the scripts stay outside this repository.
`test_whisper_skips_the_pauses_in_every_request` in `stt/python/test_worker_stt.py` holds
the options at a 2 s and a 45 s request.

## The microphone resampler filters and keeps its phase (2026-12-02)

A device that cannot open at the configured 16 kHz is resampled in the cpal callback. Each
buffer was interpolated linearly on its own: `floor(n * 16000 / rate)` samples out, the
position restarting at 0 and no low-pass. Measured on the 9900X over that code, 1000
callbacks of noise: from 48 kHz, 0.391% of the samples were lost at 512-sample buffers,
0.098% at 1024 and none at 480; from 44.1 kHz, 0.409% at 512 and none at 441. A 1 kHz tone
from 48 kHz in 512-sample buffers came out at 1003.90 Hz, with a break in the waveform
every 10.7 ms. From 48 kHz the step is exactly 3, so the interpolation took every third
sample: any tone above 8 kHz folded back into the band Whisper hears at 0.00 dB. From
44.1 kHz it folded 9 kHz back to 7 kHz at -1.2 dB and lowered 7 kHz by 0.73 dB. From 8 kHz
it left the images of a 3 kHz tone at 5 kHz at -10.2 dB.

The callback now resamples through a resampler `build_stream` makes for the stream and the
callback owns: a Kaiser-windowed sinc whose stop band starts at the lower rate's Nyquist,
80 dB down, with a transition band of 1/32 of that rate, 7.5 to 8 kHz at 16 kHz. The -6 dB
point is 7.75 kHz. libswresample, the resampler the shipped model was scored through,
measured the same way from 48 kHz through PyAV, is -0.39 dB at 7 kHz, -2.94 dB at 7.5 kHz
and -6.64 dB at 7.8 kHz, and folds 8.1 kHz back at -12.7 dB, 9 kHz at -61.4 dB and
9.5 kHz at -102.4 dB. The position of the next output is an integer
and a fraction over `16000 / gcd(rate, 16000)`, so it never drifts: the kernel is tabulated
at that many fractions, 1 from 48 kHz, 160 from 44.1 kHz, 640 from 11.025 kHz, up to 1024,
past which neighbouring rows are interpolated. The input the next output reads stays from
one callback to the next, so a buffer the `try_lock` drops has already advanced it.
`convert_to_mono_i16`, which `vad_from_wav` calls, runs a whole buffer through the same type.

Kaiser's formulas for the window's shape and length (this window is the taper over the
kernel's taps, not a decode window) are estimates. Fed 80 dB, the kernel's own response,
computed from its taps, was -79.79 dB at 8018.5 Hz with 0.00090 dB of pass band ripple,
against 0.00087 dB for 80 dB. Fed 81 dB: 490 taps from 48 kHz and 450 from 44.1 kHz, and
the response, over every row:

| from | pass band, 0-7.5 kHz | stop band, from 8 kHz | a tone through `convert_to_mono_i16` |
|---|---|---|---|
| 48 kHz | +0.00075 dB at worst | -80.88 dB at worst, at 8018 Hz | 8020 Hz folded back at -81.10 dB |
| 44.1 kHz | +0.00075 dB | -80.81 dB, at 8018 Hz | 8020 Hz at -80.92 dB |

From 8 kHz the pass band holds 0.001 dB to 3.75 kHz, and the image of a 3.9 kHz tone, at
4.1 kHz, is -87.6 dB.

**What it costs.** A release build in the `onestt-leg` image (the Docker image this host
builds and measures onestt in), load average 2.8 to 3.9, 20000 buffers of noise each: from
48 kHz a 512-sample buffer, 10.67 ms of sound, takes 28.0 us on average, 35.4 us at the
99th percentile and 203 us at worst, against 0.5 us for the interpolation it replaces;
from 44.1 kHz a 441-sample buffer takes 24.0 us, from 96 kHz a 1024-sample one 60.4 us,
from 192 kHz a 2048-sample one 122.7 us. The kernel is built when the stream opens, in
0.06 ms from 48 kHz and 3.35 ms from 11.025 kHz, whose 640 rows are 410 KiB. Each output
waits for the input half a window ahead: 245 samples at 48 kHz, 5.1 ms before the VAD
sees it.

Five tests in `mic.rs` hold this: a stream fed in buffers of 512, 480, 441, 1, 0, 1024 and
7 samples gives the samples of the signal resampled whole, from 48, 44.1 and 8 kHz; over
1000 buffers the samples still owed never pass the lookahead; tones from 8050 Hz up fold
back below the stop band; every 40th row of the kernel holds the stop band from 8000 Hz
and the ripple to 7.5 kHz; speech-band tones pass within the ripple. A resampler that
restarts at each buffer fails the first two, and linear interpolation in the kernel's place
fails the other three. No device was opened, and nobody listened to a capture through it.

## Each model's decode per window, against its encoder pass (2026-12-02)

A window's encoder pass costs the same whatever the window holds, so a worker can time it
when it starts, with no audio of its own. The whole decode of a window costs more and
depends on the speech in it. This section measures, for `medium.en`, `small.en` and `base`,
the decode of a window of speech in encoder passes, and checks that ratio on the longest
request the socket admits.

**The measure.** Each model in a process of its own, through `Transcriber` with `int8`,
`language="en"` and the decode options of the section above, filter on, on the 9900X. The
encoder pass is `WhisperModel.encode` over the log-mel of one window of zeros,
`feature_extractor.chunk_length` long (30 s for all three), timed 30 times in a row from
the first pass after the load. The speech is the accented speaker's take of the sections
above with the pauses between its 40 readings cut: 159.26 s, 385 words, 2.42 words a
second against the take's 1.05. The worker resamples it to 16 kHz, it is posted at 16 kHz
and decoded three or five times. A window's decode is the fastest of those over its 5.309
windows, and the ratio is that over the fastest encoder pass. The longest request is
`MAX_PCM_BYTES` of int16 at the default `stt.sample_rate`: 8,388,608 samples, 524.288 s,
17.476 windows of the same speech repeated, decoded once. Four runs on all 12 cores over
one afternoon, at a host load average of 3 to 33 from other containers, so every time
here is contended. Ranges are over the four runs, and the prediction uses the median ratio:

| model | fastest encoder pass | median pass | decode per window | ratio, median (range) | longest request | measured / predicted |
|---|---|---|---|---|---|---|
| `medium.en` | 659-883 ms | 718-940 ms | 2951-3661 ms | 4.364 (4.145-4.596) | 51.7-63.7 s | 0.95-1.03 |
| `small.en` | 212-299 ms | 233-321 ms | 1129-1376 ms | 5.092 (4.597-5.446) | 19.6-23.2 s | 0.87-1.10 |
| `base` | 70-107 ms | 75-116 ms | 364-492 ms | 5.233 (4.585-5.474) | 6.1-8.4 s | 0.86-1.01 |

The longest request took 19 or 20 encoder passes for its 17.476 windows, because Whisper
seeks to the last timestamp a window decoded; a ratio per window of audio carries that. A
window of speech here cost about what the section above's take cost per 30 s the filter
kept, 3.65 s (21.6 s for 177.4 s). With the filter on, a pause reaches no encoder pass, so
a request that is all speech is the most a request of its length costs. `medium.en`
answers that request in 52 to 64 s on this machine, so a CPU 1.8 to 2.4 times slower per
encoder pass reaches the 120 s the host waits for an answer.

The first pass after the load took 1.1 to 2.4 times the fastest. From the second pass,
the fastest so far was within 10% of the series' fastest in 10 of the 11 series that
recorded it, and from the fifth in the other; within 5% took 2 to 18 passes, and within 1%,
4 to 26, because the load moved under them. In one series a burst of load took
`medium.en`'s passes from 0.8 s to between 2.6 and 11.9 s for twelve passes, and the dense
decode that followed took 252.4 s, the next one 18.8 s. Timed right after a decode, an
encoder pass ran up to 11% faster than the fastest of a series after the load, so the
ratio is taken against the series, which is how a starting worker times it.

**Fewer cores.** The same, with the process held by `taskset` to 4, 2 or 1 of the cores
and the thread count set to that many, as a machine of that size counts its own, at a host
load average of 2 to 13. The prediction uses the 12-core median ratio; the own ratio is
that run's decode per window over its own fastest pass:

| cores | model | fastest encoder pass | own ratio | longest request, predicted | measured |
|---|---|---|---|---|---|
| 4 | `medium.en` | 1020 ms | 4.134 | 77.8 s | 78.0 s |
| 2 | `medium.en` | 1681 ms | 4.129 | 128.2 s | 107.6 s |
| 2 | `small.en` | 495 ms | 3.643 | 44.1 s | 28.9 s |
| 2 | `base` | 160 ms | 4.510 | 14.6 s | 12.4 s |
| 1 | `medium.en` | 2362 ms | 3.249 | 180.2 s | 139.0 s |
| 1 | `small.en` | 793 ms | 3.162 | 70.5 s | 43.5 s |

On fewer cores the encoder slows more than the rest of the decode does, and the ratio falls
with it, most for `small.en`. Predicted with the 12-core ratio, the measured decode came in
at 0.62 to 1.003 of the prediction. Against a 120 s bound, 4 cores keep `medium.en`, and 1
core steps down to `small.en`, where `medium.en` did take 139.0 s. On 2 cores the pick
(the model `auto` keeps, in the next section) follows the moment it is timed: the 1681 ms
pass predicts 128.2 s while `medium.en` decoded the request in 107.6 s, and the same
configuration timed 2157 ms in an earlier process and 1310 ms with the host quiet, which
predict 164.5 and 99.9 s. Over 40 passes on cores 0 and 1, each pass's time followed how
busy those cores' second hardware threads were (correlation 0.83): a median of 1327 ms
where they were under 10% busy, 1403 ms where they were not, with core 0 at 5.04 to
5.24 GHz. Held to two CPUs, the worker as it then shipped still counted the machine's 12
physical cores and ran 12 threads, until the change in section Whisper decodes on the CPUs
the worker may run on (2026-12-02); its pass was 2320 ms against 2157 ms with 2 threads,
one process after the other.

**What it does not hold.** One CPU: a 9900X held to fewer cores keeps its clock, its cache
and AVX-512, and no other CPU was measured. One speaker's read prompts, decoded with `int8`
and English. The scripts and the audio stay outside this repository.

## The default model is picked for the machine (2026-12-02)

`medium.en` was chosen on the 9900X's 12 cores, where the section above measured its
decode of the longest request at 52 to 64 s. A CPU 1.8 to 2.4 times slower per encoder
pass takes it past the 120 s the host reads an answer within, and the host then kills the
worker and starts another, which loads the model again. So `stt.model` defaults to `auto`,
and the worker picks its model when it starts.

**The rule.** The ladder is `medium.en`, `small.en`, `base`, most accurate first by the
2026-11-11 table, and `medium`, `small`, `base` for a language other than `en`, since an
English-only build forces English. For each rung (one model of the ladder) in turn the
worker loads the model, times five encoder passes over a window of silence, and predicts
the longest request's decode as its windows of the model's
`feature_extractor.chunk_length`, times the fastest pass, times the rung's ratio from the
section above. The multilingual builds are the sizes of the English-only ones and take
their ratios, unmeasured. The worker keeps the first rung whose prediction is at most the
bound, and deletes a rung over it before the next loads. Where no rung fits it keeps
`base` and logs that its prediction is over the bound. A model named in `stt.model` loads
as named and times nothing.

Five passes, because by the fifth after a load the fastest so far was within 10% of the
fastest of 30 in every series of the section above. Nothing is taken off the bound: on 12
cores the longest request measured 0.86 to 1.10 of its prediction, and on 4, 2 and 1 cores,
where a machine nears the bound, 0.62 to 1.003, so the prediction errs long where the pick
is close. A timing taken in a burst of load errs long too, and steps down a rung the
machine did not need to.

**The budget.** Both bounds are the host's, and `host::worker_envs` passes them as
`STT_LONGEST_REQUEST_S` and `STT_ANSWER_WITHIN_S`: one frame (the binary WebSocket frame a
request's audio arrives in) of `MAX_PCM_BYTES` of int16 at `stt.sample_rate`, 524.288 s at
the default 16 kHz, and worker_core's `DEFAULT_WORKER_READ_TIMEOUT`, 120 s. The frame is
counted at the rate `ready` declares, and a client at another rate fits more or less audio
in it: 1048.6 s at 8 kHz, 174.8 s at 48 kHz (overlord's pieces), 43.7 s at 192 kHz. On the
predictions below, `medium.en` here would take 113 to 143 s for the 8 kHz frame, 19 to
24 s for the 48 kHz one and 5 to 6 s for the 192 kHz one. The pick does not cover a client
sending below the declared rate.

**On this host.** The real `worker_stt.py`, spawned with the environment `worker_envs`
states at the defaults, `HF_HUB_OFFLINE=1` and the three English models cached, logged on
`auto`:

```
[STT] auto: 'medium.en' predicts 71.3 s for the longest request (524.3 s of audio), inside 120 s
[STT] Whisper 'medium.en' loaded on cpu (int8, 12 threads)
```

Four starts at a load average of 3 to 7 predicted 71.3, 65.0, 56.7 and 62.5 s, fastest
passes of 743 to 935 ms; the section above measured the request at 51.7 to 63.7 s. The
pick reached its loaded line 5.1 to 6.0 s after the start, where `medium.en` named reached
it in 1.2 s and logged no `auto` line.

**Fewer cores.** The same worker held by `taskset` to the cores of the section above, at a
load average of 5 to 8, its thread count the machine's 12 physical cores as it then
shipped, before the change in section Whisper decodes on the CPUs the worker may run on
(2026-12-02):

| cores | `medium.en` predicted | kept | its prediction | loaded after |
|---|---|---|---|---|
| 4 | 104.6 s | `medium.en` | 104.6 s | 8.3 s |
| 2 | 136.6 s | `small.en` | 54.2 s | 14.2 s |
| 1 | 220.2 s | `small.en` | 88.3 s | 21.4 s |

The section above measured `medium.en` on the longest request at 78.0 s on 4 cores, 107.6 s
on 2 and 139.0 s on 1, with the thread count set to the cores. The pick keeps it on 4, steps
past it on 1, where it missed the bound, and on 2 steps past it where it answered inside the
bound: twelve threads on two CPUs timed passes of 1.79 s against 1.68 s with two threads
there, and the 12-core ratio errs long on 2 cores. A machine that has 2 cores counted 2, so
only a worker held to fewer CPUs than the machine has paid the thread count, until the
change in section Whisper decodes on the CPUs the worker may run on (2026-12-02). Stepping
down, the process peaked at 1588 MiB resident against 1573 MiB for `medium.en` alone, so
the model it passed was gone before the next loaded.

**The warmup's bound.** On a fresh machine too slow for `medium.en`, the warmup downloads
`medium.en`, `small.en` and `base` in turn: 415.2 + 156.9 + 50.5 = 622.6 s on this host's
network by the 2026-11-07 times, longer than any one model's slowest, 585.8 s.
`WARMUP_READ_TIMEOUT` is that path and half again, 934 s, where it was 900 s.

**What it does not hold.** One CPU, held to fewer cores rather than smaller machines, and
the ratios are that CPU's. The multilingual ladder ran in the tests alone, with no model
loaded; those builds are not in this host's cache. A start in a burst of load predicts long
and steps down, and the log line names the prediction and the bound on every start, which
is where a smaller model than expected shows.

## The encoder pass on held CPU sets, by thread count (2026-12-02)

A worker held to fewer CPUs than the machine has still ran one decode thread per physical
core of the machine on this day, until the change in section Whisper decodes on the CPUs
the worker may run on (2026-12-02); the section above timed 12 threads on two CPUs at
1.79 s a pass against 1.68 s with two, one process each. This section times the counts a
worker on such a set could take, in alternated processes, on sets of distinct cores and on
sets holding both hardware threads of a core.

**The measure.** `medium.en` at `int8`, loaded through the worker's `_whisper` with its
thread count set, then 15 encoder passes from the first after the load, over the log-mel of
one window of zeros, the pass the pick times. Each process is held by `taskset` to one set
of the 9900X, whose CPUs N and N+12 are the two hardware threads of core N. On {0,1} and
{0,1,2,3}, distinct cores, the shipped 12 threads run against the set's CPU count; on
{0,12}, one core's two threads, and {0,1,12,13}, two cores' four, the set's CPU count runs
against its distinct cores. A round runs both counts of each set, one process each, and the
order inside a pair swaps every round. Ten rounds ran from 18:19 to 18:51 and from 19:09 to
19:31, at a host load average of 4.9 to 26.5 from other work on the host, which peaked in
two bursts. Part of that work was another process's Whisper decodes, through a second
`stt_server` on the same CPUs, until about 18:54 and from about 19:05 to 19:16: rounds 1 to
7 ran under it, and likely the start of round 8. A pair is marked burst where the 1-minute
load average reached 12 at either end of either process, and the counts below are over the
other pairs: 7 on {0,1} and {0,12}, 6 on the other two. The load average is read when the
process starts and when it ends. On the distinct-core sets the last column is how busy each
hardware sibling outside the set, CPUs 12 and 13 or 12 to 15, was over the 15 passes, from
`/proc/stat`.

{0,1}:

| round | threads | fastest | median | load average | siblings outside the set busy |
|---|---|---|---|---|---|
| 1 | 12 | 1772 ms | 1840 ms | 6.6 → 8.1 | 18% / 17% |
| 1 | 2 | 1955 ms | 2025 ms | 7.8 → 7.3 | 36% / 33% |
| 2 | 2 | 1761 ms | 2053 ms | 6.6 → 6.3 | 38% / 32% |
| 2 | 12 | 1967 ms | 2120 ms | 6.3 → 9.3 | 22% / 23% |
| 3 | 12 | 1810 ms | 2094 ms | 7.7 → 9.7 | 21% / 22% |
| 3 | 2 | 1902 ms | 1993 ms | 9.7 → 10.4 | 34% / 33% |
| 4 | 2 | 1534 ms | 2024 ms | 10.4 → 11.2 | 34% / 29% |
| 4 | 12 | 1735 ms | 1911 ms | 11.2 → 10.8 | 9% / 11% |
| 5 | 12 | 1932 ms | 2153 ms | 9.4 → 11.1 | 24% / 25% |
| 5 | 2 | 2024 ms | 2091 ms | 11.1 → 8.5 | 46% / 46% |
| 6, burst | 2 | 3162 ms | 3654 ms | 21.6 → 22.6 | 85% / 85% |
| 6, burst | 12 | 2773 ms | 3188 ms | 22.6 → 26.5 | 81% / 82% |
| 7 | 12 | 1984 ms | 2122 ms | 8.2 → 11.4 | 24% / 24% |
| 7 | 2 | 1806 ms | 2163 ms | 11.4 → 9.3 | 55% / 51% |
| 8 | 2 | 1862 ms | 2073 ms | 6.9 → 6.8 | 36% / 38% |
| 8 | 12 | 1940 ms | 2137 ms | 6.8 → 9.5 | 18% / 18% |
| 9, burst | 12 | 2879 ms | 3064 ms | 10.5 → 14.1 | 68% / 68% |
| 9, burst | 2 | 1500 ms | 1706 ms | 14.1 → 11.0 | 32% / 30% |
| 10, burst | 2 | 1963 ms | 3215 ms | 17.1 → 15.0 | 78% / 80% |
| 10, burst | 12 | 1896 ms | 3107 ms | 15.0 → 16.2 | 52% / 56% |

{0,1,2,3}:

| round | threads | fastest | median | load average | siblings outside the set busy |
|---|---|---|---|---|---|
| 1 | 12 | 1437 ms | 1583 ms | 4.9 → 7.2 | 34% / 37% / 37% / 33% |
| 1 | 4 | 1493 ms | 1733 ms | 7.2 → 7.9 | 42% / 46% / 50% / 37% |
| 2 | 4 | 1458 ms | 1550 ms | 7.5 → 7.0 | 23% / 33% / 39% / 20% |
| 2 | 12 | 1373 ms | 1498 ms | 7.0 → 9.3 | 18% / 21% / 20% / 17% |
| 3 | 12 | 1356 ms | 1590 ms | 7.8 → 9.8 | 40% / 42% / 44% / 39% |
| 3 | 4 | 1340 ms | 1401 ms | 9.7 → 9.5 | 40% / 49% / 53% / 38% |
| 4 | 4 | 1397 ms | 1544 ms | 7.8 → 9.9 | 52% / 55% / 59% / 48% |
| 4 | 12 | 1425 ms | 1601 ms | 9.9 → 11.4 | 37% / 42% / 42% / 42% |
| 5, burst | 12 | 1747 ms | 2513 ms | 8.2 → 15.1 | 82% / 83% / 84% / 84% |
| 5, burst | 4 | 1852 ms | 2980 ms | 15.1 → 24.1 | 91% / 90% / 91% / 89% |
| 6, burst | 4 | 2230 ms | 2837 ms | 19.1 → 21.6 | 83% / 84% / 85% / 84% |
| 6, burst | 12 | 2270 ms | 2423 ms | 21.3 → 26.0 | 85% / 85% / 86% / 85% |
| 7 | 12 | 1399 ms | 1593 ms | 5.9 → 8.1 | 33% / 36% / 40% / 35% |
| 7 | 4 | 1442 ms | 1545 ms | 8.1 → 8.6 | 32% / 38% / 38% / 27% |
| 8 | 4 | 1513 ms | 1664 ms | 7.1 → 6.9 | 18% / 29% / 29% / 15% |
| 8 | 12 | 1309 ms | 1472 ms | 6.9 → 7.6 | 13% / 16% / 17% / 12% |
| 9, burst | 12 | 2089 ms | 2356 ms | 15.0 → 18.8 | 83% / 86% / 86% / 86% |
| 9, burst | 4 | 1396 ms | 2407 ms | 18.8 → 17.9 | 84% / 85% / 86% / 81% |
| 10, burst | 4 | 1681 ms | 2808 ms | 21.5 → 21.7 | 78% / 79% / 79% / 77% |
| 10, burst | 12 | 2388 ms | 2635 ms | 21.7 → 23.6 | 83% / 89% / 85% / 88% |

{0,12}:

| round | threads | fastest | median | load average |
|---|---|---|---|---|
| 1 | 2 | 2632 ms | 2669 ms | 7.3 → 7.1 |
| 1 | 1 | 3079 ms | 3116 ms | 7.1 → 4.9 |
| 2 | 1 | 3078 ms | 3116 ms | 9.3 → 8.4 |
| 2 | 2 | 2626 ms | 2668 ms | 8.4 → 7.5 |
| 3 | 2 | 2574 ms | 2688 ms | 10.4 → 9.6 |
| 3 | 1 | 3115 ms | 3170 ms | 9.6 → 7.8 |
| 4 | 1 | 3030 ms | 3089 ms | 10.8 → 8.4 |
| 4 | 2 | 2699 ms | 2796 ms | 8.4 → 7.8 |
| 5 | 2 | 2606 ms | 2689 ms | 8.5 → 8.3 |
| 5 | 1 | 3052 ms | 3213 ms | 8.3 → 8.2 |
| 6, burst | 1 | 4192 ms | 4690 ms | 26.5 → 21.8 |
| 6, burst | 2 | 3159 ms | 3497 ms | 21.8 → 19.1 |
| 7 | 2 | 2469 ms | 2509 ms | 9.3 → 9.3 |
| 7 | 1 | 2986 ms | 3064 ms | 9.3 → 5.9 |
| 8 | 1 | 2733 ms | 3061 ms | 9.5 → 7.5 |
| 8 | 2 | 2540 ms | 2612 ms | 7.5 → 7.1 |
| 9, burst | 2 | 2689 ms | 3489 ms | 11.0 → 13.4 |
| 9, burst | 1 | 2902 ms | 4496 ms | 13.4 → 15.0 |
| 10, burst | 1 | 3242 ms | 4968 ms | 16.2 → 20.4 |
| 10, burst | 2 | 2802 ms | 3788 ms | 20.4 → 21.5 |

{0,1,12,13}:

| round | threads | fastest | median | load average |
|---|---|---|---|---|
| 1 | 4 | 1583 ms | 1669 ms | 7.9 → 7.4 |
| 1 | 2 | 1847 ms | 1897 ms | 7.4 → 6.6 |
| 2 | 2 | 1727 ms | 1762 ms | 9.3 → 7.8 |
| 2 | 4 | 1554 ms | 1663 ms | 7.8 → 7.7 |
| 3 | 4 | 1505 ms | 1572 ms | 9.5 → 10.0 |
| 3 | 2 | 1700 ms | 1876 ms | 10.0 → 10.4 |
| 4 | 2 | 1713 ms | 1841 ms | 11.4 → 10.3 |
| 4 | 4 | 1563 ms | 1651 ms | 10.3 → 9.4 |
| 5, burst | 4 | 1342 ms | 2439 ms | 24.1 → 23.4 |
| 5, burst | 2 | 2763 ms | 3194 ms | 23.4 → 21.6 |
| 6, burst | 2 | 2986 ms | 3274 ms | 26.0 → 25.1 |
| 6, burst | 4 | 2650 ms | 2763 ms | 25.1 → 24.6 |
| 7 | 4 | 1546 ms | 1708 ms | 8.6 → 9.0 |
| 7 | 2 | 1714 ms | 1761 ms | 9.0 → 6.9 |
| 8 | 2 | 1606 ms | 1692 ms | 7.6 → 7.1 |
| 8 | 4 | 1708 ms | 2200 ms | 7.1 → 10.5 |
| 9, burst | 4 | 2710 ms | 2766 ms | 17.9 → 17.7 |
| 9, burst | 2 | 1785 ms | 3057 ms | 17.7 → 17.1 |
| 10, burst | 2 | 1895 ms | 3238 ms | 23.6 → 22.7 |
| 10, burst | 4 | 1728 ms | 1929 ms | 22.7 → 22.0 |

**What it shows.** A count's spread is the range of its fastest passes over its processes
in the pairs not marked burst, and a difference between two counts lies inside the spread
where their ranges overlap.

- {0,1}: 12 threads were faster than 2 in 3 of 7 pairs on the fastest pass and in 3 of 7 on
  the median, by −9.4 to +13.1 % on the fastest, a median of +4.2 % (+3.0 % on the median
  pass). 2 threads' fastest passes ranged 1534 to 2024 ms between processes and 12 threads'
  1735 to 1984 ms, so the difference is inside the spread. CPUs 12 and 13 were less busy
  beside the 12-thread process than beside the 2-thread one in all 7 pairs, 9 to 25 %
  against 29 to 55 %, and the 12-thread process was still not the faster one; what moved
  that other load was not measured.
- {0,1,2,3}: 12 threads were faster than 4 in 4 of 6 pairs on the fastest pass, a median of
  −3.4 %, and in 3 of 6 on the median, −0.1 %. 4 threads' fastest passes ranged 1340 to
  1513 ms and 12 threads' 1309 to 1437 ms: inside the spread.
- {0,12}: 2 threads were faster than 1 in all 7 pairs, and in all 10 with the burst ones,
  by 7.1 to 17.4 % on the fastest pass, a median of 14.6 % (14.7 % on the median pass).
  Every 2-thread process's fastest pass, 2469 to 2699 ms, was under every 1-thread
  process's, 2733 to 3115 ms: outside the spread.
- {0,1,12,13}: 4 threads were faster than 2 in 5 of 6 pairs, a median of 9.9 % on the
  fastest pass and 8.0 % on the median. 2 threads' fastest passes ranged 1606 to 1847 ms
  and 4 threads' 1505 to 1708 ms: inside the spread, by the 102 ms where they overlap.

In a burst pair the process the burst met lost whatever its count: on {0,1} in round 9 the
12-thread process ran as the load average rose to 14.1 and timed 2879 ms, and the 2-thread
one after it 1500 ms.

**What it does not hold.** One CPU, and the sets of one host's numbering. The encoder pass
alone, not a whole decode. A CPU quota (`docker --cpus`, a CFS limit) leaves the affinity
whole and was not measured. At this host's load the pairs on {0,1} and {0,1,2,3} do not
separate 12 threads from the set's count. Every pair not marked burst but round 8's was
taken while those decodes shared the CPU, so none of the counts above is from a quiet
host. The scripts stay outside this repository.

## Whisper decodes on the CPUs the worker may run on (2026-12-02)

The worker passes Whisper one decode thread per CPU its process may run on, and no more
than the machine's physical cores: `psutil.Process().cpu_affinity()` counted and capped at
`psutil.cpu_count(logical=False)`, read each time the model loads. Until this day it
passed the machine's physical cores whatever the process was held to, so a worker held by
`taskset` to two of the 9900X's 12 cores ran 12 threads. `taskset` and a container's
cpuset hold a process by its affinity, and on Windows so do an affinity mask and a job's
affinity limit. Where psutil cannot count cores the logical CPU count stands in, where
nothing can, 0 leaves faster-whisper's four, and where psutil reads no affinity, as on
macOS, the machine's count stands.

**Why this count.** Capped at the physical cores, because on the whole machine 12 threads
beat 24 in 10 of 11 pairs (section Whisper decodes on every physical core, measured
2026-11-07) and CTranslate2's guidance is not to run more threads than physical cores; an
unrestricted worker on the 9900X still runs 12. On sets of distinct cores the section above
did not separate the shipped 12 threads from the set's count at this host's load, and the
two pairs of the section Each model's decode per window, against its encoder pass
(2026-12-02) and the section The default model is picked for the machine (2026-12-02), each
on two CPUs, favoured the set's count, 2157 against 2320 ms and 1.68 against 1.79 s. On sets
holding both hardware threads of a core the count is the CPUs and not the distinct cores: on
{0,12} 2 threads beat 1 in all 7 pairs not marked burst, by a median of 14.6 %, outside the
spread, and on {0,1,12,13} 4 beat 2 in 5 of 6. The two measures differ on what a core's
second hardware thread is worth, one when all 12 cores decode and the other on one or two of
them, the second taken while another process's decodes shared the CPU; what makes that
difference was not measured, and the cap and the affinity's count each follow the measure of
their own case. psutil has no per-core map, and none is read.

**On this host.** The real `worker_stt.py`, spawned with the environment `worker_envs`
states at the defaults and `HF_HUB_OFFLINE=1`, `medium.en` named, at load averages of 7.8
to 8.3, 9.2 to 12.4 and 12.4 to 12.5:

```
taskset -c 0,1    [STT] Whisper 'medium.en' loaded on cpu (int8, 2 threads)
unrestricted      [STT] Whisper 'medium.en' loaded on cpu (int8, 12 threads)
taskset -c 0,12   [STT] Whisper 'medium.en' loaded on cpu (int8, 2 threads)
```

Under `auto`, held by `taskset -c 0,1`, at a load average of 7.7 to 6.6:

```
[STT] auto: 'medium.en' predicts 123.8 s for the longest request, over 120 s
[STT] auto: 'small.en' predicts 55.8 s for the longest request (524.3 s of audio), inside 120 s
[STT] Whisper 'small.en' loaded on cpu (int8, 2 threads)
```

`taskset -c 0-3` loaded with 4 threads and `taskset -c 0` with 1. Against the worker of the
commit before this change, which runs the machine's 12 threads, one process of each per
round on each set, the order swapped every round, from 19:43 to 19:46 UTC:

| set | round | threads | `medium.en` predicted | kept | its prediction | loaded after | load average |
|---|---|---|---|---|---|---|---|
| {0,1} | 1 | 12 | 127.9 s | `small.en` | 51.6 s | 12.9 s | 8.3 → 7.7 |
| {0,1} | 1 | 2 | 123.8 s | `small.en` | 55.8 s | 12.8 s | 7.7 → 6.6 |
| {0,1} | 2 | 2 | 134.7 s | `small.en` | 53.6 s | 13.6 s | 6.3 → 5.8 |
| {0,1} | 2 | 12 | 128.8 s | `small.en` | 52.3 s | 14.0 s | 5.8 → 6.3 |
| {0,1} | 3 | 12 | 146.7 s | `small.en` | 58.6 s | 15.0 s | 7.3 → 7.8 |
| {0,1} | 3 | 2 | 131.2 s | `small.en` | 55.0 s | 13.5 s | 7.8 → 7.0 |
| {0,1,2,3} | 1 | 12 | 94.8 s | `medium.en` | 94.8 s | 7.5 s | 6.6 → 6.8 |
| {0,1,2,3} | 1 | 4 | 84.9 s | `medium.en` | 84.9 s | 6.6 s | 6.8 → 6.3 |
| {0,1,2,3} | 2 | 4 | 104.9 s | `medium.en` | 104.9 s | 8.5 s | 7.1 → 6.8 |
| {0,1,2,3} | 2 | 12 | 95.4 s | `medium.en` | 95.4 s | 7.8 s | 6.8 → 7.3 |
| {0,1,2,3} | 3 | 12 | 96.1 s | `medium.en` | 96.1 s | 7.9 s | 7.0 → 7.7 |
| {0,1,2,3} | 3 | 4 | 100.6 s | `medium.en` | 100.6 s | 8.1 s | 7.7 → 7.5 |

On {0,1} both counts stepped past `medium.en` in every round: 12 threads predicted 127.9 to
146.7 s and 2 threads 123.8 to 134.7 s, 2 threads lower in 2 of 3 pairs, by −10.6 to
+4.6 %. On {0,1,2,3} both kept it: 94.8 to 96.1 s at 12 threads and 84.9 to 104.9 s at 4,
4 threads lower in 1 of 3 pairs, by −10.4 to +10.0 %. The ranges overlap on both sets. On
two cores of this host the thread count does not decide the pick: the 12-core ratio errs
long there (`medium.en` predicted 128.2 s and decoded the longest request in 107.6 s, in the
section Each model's decode per window, against its encoder pass (2026-12-02)), and the
load moves the prediction more than the count does. This worker, started on the same sets
a few minutes earlier at a load average of 12.5 to 16.4, predicted 234.5 and 251.9 s on
{0,1} and 190.4 and 181.3 s on {0,1,2,3} and kept `small.en` on both, kept `base` on {0},
and unrestricted kept `medium.en` at 111.4 and 49.7 s.

In a container of this host's Docker, an 8-CPU VM, `--cpuset-cpus=0,1` left the affinity
[0, 1] and the worker's count at 2, and `--cpus=2` left all 8 CPUs in the affinity and the
count at 8.

**What it does not hold.** A CPU quota (`docker --cpus`, a Kubernetes CPU limit, a Windows
job's CPU rate control) leaves the affinity whole and is not read: a worker under one runs
a thread per physical core of the machine. On Windows psutil reads one processor group's
affinity mask, so on a machine past 64 logical processors the count is at most that group's
CPUs. Windows CPU Sets are not an affinity mask and are not read. No Windows host measured
any of this; CI's Windows leg runs the tests against Windows' psutil. The count is read
when the model loads, so an affinity changed after that leaves the count as it was until
the worker starts again. One CPU, as in the sections above. The scripts stay outside this
repository.

## A Silero frame costs about 50 us (2026-12-02)

`RustVad` runs each frame through `voice_activity_detector` 0.2.1. That crate builds one
ONNX Runtime session per process, with one intra-op and one inter-op thread, at the first
detector, and every detector shares it behind an `Arc<Mutex>`; a detector holds only its
own hidden state, a zeroed `(2, 1, 128)` array at build and after its `reset()`. `ort`
2.0.0-rc.10 declares its `Session` `Send` and `Sync`, so `RustVad` is both: a scratch crate
that asks for `T: Send + Sync` of `audio_core::vad::RustVad` compiles. The VAD loop is an
OS thread for the jitter alone
([its section](#the-vad-loop-is-an-os-thread-not-a-tokio-task)).

A release build in the `onestt-leg` image, in the 8-CPU VM this host's Docker runs on the
9900X, at a load average of 2.3 to 2.6: 100 calls of `RustVad::predict` to warm, then 2000
timed ones, all on one frame of 512 samples of noise, four runs:

| run | mean | median | 99th percentile |
|---|---|---|---|
| 1 | 56 us | 50 us | 120 us |
| 2 | 61 us | 53 us | 140 us |
| 3 | 59 us | 52 us | 133 us |
| 4 | 58 us | 50 us | 127 us |

A frame is 32 ms of sound at 16 kHz, so the detector takes under 0.2 % of one CPU. The
frames were noise; speech was not timed. The probe stays outside this repository.

## Every documented step, typed on a clean machine (2026-12-03)

Each command the documentation gives a reader, typed as written in a fresh `ubuntu:24.04`
container (the image of 2026-10-25, `sha256:d9b8c34d61a9`), its exit code and output
compared with the document. The container starts with what a clean machine with Python
holds: `ca-certificates`, `curl`, `git` and `python3`, which is 3.12.3. Docker 26.1.5, in
the 8-CPU VM (Debian 13, 7.8 GiB) this host's Docker runs on the 9900X. Rust comes from
rustup: 1.88.0, the floor, for every build a reader types, and stable where a line mirrors
CI or the release workflow. The apt lines run as root, with `-y` since a container has no
terminal to confirm them, and every line after them as the image's user `ubuntu`: the state
directories and `cargo install --root` behave differently for root.
`https://github.com/bitbloop/onestt` answers 404 until the repository is published, so
`git clone` of it exits 128 (`could not read Username for 'https://github.com'`) and a local
copy of the tree stands in for the clone. A line that fails is read against the
code, the document corrected, and the corrected line typed again in a new container. The
speech is whisper.cpp's `jfk.wav`, 11.0 s of public-domain speech, 16 kHz mono 16-bit. The
scripts, the inputs and every output stay outside this repository.

Every transcription below printed the same words, the reference text exactly: "And so my
fellow Americans, ask not what your country can do for you, ask what you can do for your
country."

### README.md: Quick start, Requirements, Install and Run

As written before this run. The rows for `python`, `cc` and the venv ran as root in a container
holding only the clean machine's packages. The other three ran as `ubuntu` in one that also
held `build-essential`, `python3-venv` and `libasound2-dev`, and their second sentences as
root in one holding `build-essential`, `libasound2-dev`, `pkg-config` and `python3-pip`:

| line | exit | output |
|---|---|---|
| `python --version` | 127 | `python: command not found`: Ubuntu has `python3` and no `python` |
| the Quick start's `cargo build --release --features server,cli …` | 101 | ``linker `cc` not found``, after 6.9 s |
| the Quick start's `python3 -m venv .venv` | 1 | `ensurepip is not available`, naming `apt install python3.12-venv` |
| `cargo build --release --features server --bin mic_server …` | 101 | `openssl-sys`: `pkg-config` could not be found. With `pkg-config` and no `libssl-dev`: `Could not find directory of OpenSSL installation`. `ort-sys` downloads ONNX Runtime at build time through `ureq` and `native-tls` |
| `cargo install --path stt/rust --features server,mcp,cli --root /opt/onestt` | 101 | `failed to create directory /opt/onestt`: `Permission denied` |
| `python3 -m pip install -r stt/requirements.txt` | 1 | `/usr/bin/python3: No module named pip`. With `python3-pip` installed: `error: externally-managed-environment` (PEP 668) |

README.md now names `build-essential` and `python3-venv` in the Quick start and in
Requirements, `libasound2-dev libssl-dev pkg-config` to build `mic_server`, `--root ~/.local`
for the second install, and a venv's interpreter for the worker's packages. As corrected,
in a new container, the Quick start's apt line before the Quick start and the `mic_server`
line before Install, on Rust 1.88.0:

| line | exit | time | output |
|---|---|---|---|
| `apt install build-essential python3-venv` | 0 | 14.6 s | |
| the Quick start's `cargo build` | 0 | 20.5 s | |
| `python3 -m venv .venv && .venv/bin/pip install -r stt/requirements.txt` | 0 | 19.2 s | `faster-whisper-1.2.1`; the venv is 422 MB |
| `onestt transcribe /wav/jfk.wav`, cold, `base`, no model cache | 0 | 9.3 s | `starting the STT server`, the words, `9136ms in the server`; the model cache is then 142 MB |
| the same, warm | 0 | 0.45 s | the words, `445ms in the server` |
| `pkill stt_server` | 0 | | the log: `[Shutdown] stop signal — closing sessions`, `sessions closed`, `worker stopped`, `done`, 6 ms; no `stt_server` or worker left |
| `apt install libasound2-dev libssl-dev pkg-config` | 0 | 2.6 s | |
| the four per-binary builds | 0 | 2.9, 17.3, 6.9, 17.8 s | `stt_server` 4,809,568 B, `stt_mcp` 7,204,880, `onestt` 5,276,320 and `mic_server` 33,377,080, in one `target/release/` with no library beside them |
| `cargo install --path stt/rust --features server,mcp,cli` | 0 | 26.5 s | `onestt`, `stt_mcp` and `stt_server` in `~/.cargo/bin` |
| the same with `--root ~/.local` | 0 | 2.4 s | the three in `~/.local/bin`; cargo warns that it is not on `PATH` |
| the installed `stt_server`, from `/tmp`, no module named | 1 | | `no worker script at /home/ubuntu/.cargo/bin/python/worker_stt.py: set module_dir … or STT_SERVER__MODULE_DIR in the environment, to the checkout's stt/ directory` |
| `STT_SERVER__MODULE_DIR=… STT_SERVER__PYTHON_EXE=… stt_server`, from `/tmp`, each install | 0 | ready in 3.9 and 3.6 s | the installed `onestt` beside it printed the words; SIGTERM and SIGINT ended it in 8 and 10 ms |
| `.venv/bin/python -m pip install -r stt/requirements.txt` | 0 | 0.6 s | every requirement already satisfied |
| `./target/release/stt_server`, no interpreter named | 1 | | `python_exe names no interpreter: set python_exe in /home/ubuntu/onestt/stt/stt_server.toml or STT_SERVER__PYTHON_EXE in the environment, …` |
| `STT_SERVER__PYTHON_EXE=… ./target/release/stt_server`, then SIGINT; again, a transcription, then SIGTERM | 0, 0 | ready in 4.0 and 3.4 s | the four `[Shutdown]` lines, the exit 7 ms after each signal |
| `python_exe` uncommented in `stt/stt_server.toml`, then SIGINT | 0 | ready in 3.4 s | the same, 8 ms |
| `./target/release/mic_server`, then SIGINT; again, then SIGTERM | 0, 0 | listening 2 ms after its first line | `input device: null`, `mic_server listening on ws://127.0.0.1:41772/ws — the microphone opens with the first subscriber, not now`, then `[Shutdown] stop signal — closing sessions`, `sessions closed`, `done`, within 1 ms |
| `./target/release/onestt transcribe /wav/jfk.wav` | 0 | 3.9 s | starts the server, the words |
| `./target/release/onestt listen --seconds 5` | 3 | 0.16 s | starts `mic_server`, then `cannot open the microphone: failed to query input configs: The requested device is no longer available. …`: the container has no sound device |

The cold command took 9.3 s here and 12.6 s in the `ubuntu` container of the first table;
each stop came with no request in flight. Not run: the clone from the public URL, until the
repository is published; `DirectML.dll`, which only the Windows build places; a
microphone, which no machine that runs these steps reaches.

### docs/cli.md: the commands, the answers and a cold machine

One new container, `--cpus 8`, with the Quick start's and `mic_server`'s apt lines, the
three binaries built on Rust 1.88.0 and the Quick start's venv. `STT_SERVER__PYTHON_EXE`
named the venv's interpreter and nothing named a model, so `stt.model` was `auto`; the
Hugging Face cache did not exist. Times are the command's wall clock.

With no server, no config and no interpreter (`onestt` copied alone into an empty
directory, `STT_SERVER__PYTHON_EXE` unset), every line exited 0 in 2 ms: `--version` and
`-V` printed `onestt 0.1.0`; `--help` and `help` printed byte-identical text, the long
form with `Both verbs hold no model…` and the exit-code listing; `-h` printed the short
form. With `--json` before or after the verb each printed one object:
`{"command":"version","ok":true,"text":"onestt 0.1.0","version":"0.1.0"}`, and for help
`command`, `ok` and `text` alone.

Each refusal below printed nothing on stdout and `onestt: ` and its sentence on stderr;
with `--json` the object went to stdout, and no server was running after any of them:

| line | exit | sentence |
|---|---|---|
| `onestt` | 2 | `'onestt' requires a subcommand but one was not provided` |
| `onestt nonsense` | 2 | `unrecognized subcommand 'nonsense'` |
| `onestt transcribe` | 2 | `the following required arguments were not provided:` |
| `onestt transcribe "  "` | 2 | `invalid value '  ' for '<FILE>': it is blank` |
| `onestt transcribe a.wav b.wav` | 2 | `unexpected argument 'b.wav' found` |
| `onestt listen --seconds` | 2 | `a value is required for '--seconds <SECONDS>' but none was supplied` |
| `onestt listen --seconds soon` | 2 | `invalid value 'soon' for '--seconds <SECONDS>': invalid float literal` |
| `onestt help listen` | 2 | `unexpected argument 'listen' found` |
| a missing file; the same, relative, from `/tmp` | 1 | `/tmp/in/nope.wav: No such file or directory (os error 2)`; `/tmp/nope.wav: …` |
| 64 bytes of an ID3 tag | 1 | `…: not a RIFF/WAVE file` |
| the speech as stereo; as 8-bit | 1 | `need 16-bit mono, got 16-bit x2`; `got 8-bit x1` |
| a header with no data chunk | 1 | `…: no data chunk` |
| a data chunk of no samples | 1 | `/tmp/in/zero_samples.wav holds no audio` |
| a file of 16 MiB and one byte | 1 | `…: larger than the 16 MiB one request to the STT server carries` |
| a directory; `/dev/null`; a FIFO | 1 | `…: not a regular file`, the FIFO in 2 ms with no writer |

Every one took 2 to 3 ms.

No server could be reached, each at exit 3:

| case | sentence |
|---|---|
| `onestt` with no `stt_server` beside it | warns `no stt_server binary beside this one — auto-start is off`, then ``no STT server is running at 127.0.0.1:8771 and auto-start is disabled — start one with `cargo run --release --features server --bin stt_server` `` |
| the checkout's `onestt`, no interpreter named | `the STT server exited before it listened (exit status: 1) — see /home/ubuntu/.local/state/stt_core/stt_server.log`, in 0.16 s; the log holds `python_exe names no interpreter: …` |
| `python3 -m http.server 8771` on the port | `cannot reach the STT server at ws://127.0.0.1:8771/ws: WebSocket protocol error: HTTP version must be 1.1 or higher` |
| `listen` with `mic_server` moved out of `target/release/` | warns that auto-start is off, then `no mic server is running at 127.0.0.1:41772 and auto-start is disabled — start one with …` |
| `listen --seconds 5`, `listen` and `listen --seconds 3600` with `mic_server` built | starts `mic_server`, then `cannot open the microphone: failed to query input configs: The requested device is no longer available. For example, it has been unplugged.`; the 3600 s request logged `capped at 30s` first |

The named `cargo run` line, typed from a checkout's root, built `stt_server` and started it.

**The cold command.** `onestt transcribe jfk.wav` started the server, which listened at
once (`(warming)`), took the request, and downloaded `medium.en` inside its warmup. The
cache held 2.6 MB at 6 s, 338 MB from 12 to 24 s, and all 1,530,558,899 bytes by 36 s;
the worker then logged `[STT] auto: 'medium.en' predicts 87.5 s for the longest request
(524.3 s of audio), inside 120 s`, `Whisper 'medium.en' loaded on cpu (int8, 8 threads)`,
and the server `[Start] ready in 46.6s`. The command printed the words at exit 0 after
49.4 s, the server's log reading `46463ms queued + 2768ms model`. It did not reach the
client's 120 s: the warmup fits it here, where on 2026-11-07 the same model's download
alone took 415 s
([its section](#a-first-model-download-is-read-under-its-own-bound-2026-11-07)). The next
two commands took 2.71 and 2.64 s. After every command the server and its worker were
still running.

Warm, `--json` before the verb, between it and the file, and after the file printed one
object with `command`, `elapsed`, `ok`, `path`, `sample_rate`, `seconds`, `speech` and
`text`; the 48 kHz copy gave `"sample_rate":48000`, `jfk.wav` typed relative from its
directory gave `"path":"/tmp/in/jfk.wav"`, and 2 s of silence gave
`(no speech in 2.00s of audio)`, `"speech":false`, at exit 0 in 7 ms. A failure carried
`command`, `error`, `ok` and `text`.

docs/cli.md now says that the cold command answers when the download and the load end
inside its 120 s, and exits 1 only when they do not; that the exit 3 for a missing
`stt_server` names the `cargo run` line; and what a missing interpreter answers. Its help
sample showed `Usage:` straight after the first sentence, where the text has the
`Both verbs…` paragraph between them, and now shows the paragraph. Not run: the two
`listen` answers with words or a quiet window, and the clamp's `"requested":3600`
beside `"seconds":30`, which need a capture device; and a worker that answers an error.

### Racing, killed and stopped servers

A new container as above, `STT_SERVER__STT__MODEL=base` so each start after the first
loads in about 4 s, no model cache at first. A request in flight is `jfk.wav` 30 times
over, 330 s, which `base` takes 11.9 s for here; each kill came 1.1 s after the server
logged `recv 330.0s of audio`. Process lists were sampled every 100 ms.

| case | the command | the processes and the log |
|---|---|---|
| two `onestt transcribe jfk.wav` started together, no server, no cache | both exit 0 with the words, at 10.5 and 11.0 s | one `stt_server` pid at every sample; one `listening on` line; the second client logged `another process is starting the STT server — waiting for it` |
| `stt_server` killed with `SIGKILL` mid-request | exit 1 at once: `STT server connection failed: WebSocket protocol error: Connection reset without closing handshake` | the worker finished the transcription, failed on `BrokenPipeError` writing the answer, and exited 13.8 s after the kill. The next command started a new server and printed the words at exit 0, 4.9 s |
| an idle `stt_server` killed with `SIGKILL` | | the worker saw stdin EOF and exited 105 ms later |
| the worker killed with `SIGKILL` mid-request | exit 0, the transcript, 16.6 s | `Worker EOF`, `worker crashed: worker exited before sending done, retrying...`; the new worker loaded `base` inside the retried request and answered it. The next command took 0.55 s on that worker |
| `SIGTERM` to `stt_server` mid-request | exit 1 after 11.1 s: the same `Connection reset` | `[Shutdown] stop signal — closing sessions` and `sessions closed` 0.1 ms apart, then 10.0 s later `a transcription still holds the worker after 10s — exiting without stopping it` and `done`; the process was gone 10.03 s after the signal and the worker 2 ms after it, with no traceback |
| `SIGTERM` to an idle `stt_server` | | the four `[Shutdown]` lines, gone 53 ms after the signal, the worker with it |
| `SIGTERM` to an idle `mic_server` | exit 0 | `[Shutdown] stop signal — closing sessions`, `sessions closed`, `done`, 1 ms |

The worker-kill answer was the same 157 characters as two uninterrupted transcriptions of
the file (`cmp`: same): `base` writes the 30 repeats as about one and a half, which
is the model on that input and not the retry.

stt/README.md said that a server whose grace runs out exits and its worker then sees
stdin EOF. The worker died 2 ms after the server, in the middle of a transcription and
with no traceback: the task holding it is dropped as the process exits, and
`worker_core` spawns it with `kill_on_drop`. The text now says so, and that a `SIGKILL`ed
server's worker exits on EOF when idle and on the closed pipe when transcribing.

A defect, recorded and not fixed here: the session wait does not wait for a session. A
WebSocket session is an upgraded connection, which axum's graceful shutdown does not
track, so `sessions closed` is logged with a transcription's session still open, and that
session ends with the process, its client reading a connection reset instead of a close
frame. Both waits still end within `SHUTDOWN_GRACE_S`, since the worker's wait holds for
the transcription. The fix is `server_core::Sessions`, which both servers' serve tasks now
wait on, and its runs are
[A stop ends each session with a close frame](#a-stop-ends-each-session-with-a-close-frame-2026-12-03).

### The MCP registration and a client over stdio

stt/README.md's registration named `stt_mcp.exe` and `mic_server.exe` while saying only
Windows adds `.exe`. Typed on this host with `<checkout>` filled in, `HOME` and
`CLAUDE_CONFIG_DIR` set to an empty scratch directory, `claude` 2.1.316, and the binaries
built on Rust 1.88.0:

| line | exit | output |
|---|---|---|
| `claude mcp add -s user stt <checkout>/target/release/stt_mcp.exe -e …`, as written | 0 | `Added stdio MCP server stt … to user config`, in the scratch `.claude.json` |
| `claude mcp list` | 0 | `stt: …/stt_mcp.exe - ✘ Failed to connect — ENOENT: no such file or directory, posix_spawn …` |
| the same lines without `.exe`, as corrected | 0 | `stt: …/target/release/stt_mcp - ✔ Connected`, 192 ms |
| `claude mcp remove -s user stt`, then `claude mcp list` | 0, 0 | `Removed MCP server stt from user config`; `No MCP servers configured.` |
| the JSON block as corrected, `<checkout>` filled in, as a project's `.mcp.json` | 0 | valid JSON; `claude mcp list` from that directory: `stt: … - ⏸ Pending approval (run claude to approve)`, `Scope: Project config (shared via .mcp.json)`, the three variables as written |

This host's own `.claude.json`, `.claude/settings.json` and `.claude/settings.local.json`
hashed the same before and after each run, and its user-scope servers stayed the one it
had.

A real client, the Python `mcp` SDK 2.3.0 in a venv, started the `stt_mcp` of a fresh
container (built as README.md's Install gives it, `python_exe` set in
`stt/stt_server.toml`, the default model, no cache, no server running) with the JSON's
three variables and its working directory at the WAVs:

| request | time | answer |
|---|---|---|
| `initialize` | 4 ms | `serverInfo` `{"name": "stt", "version": "0.1.0"}`, protocol `2025-11-25`, the instructions; no server started |
| `tools/list` | 1 ms | `listen` with an optional number `seconds`; `transcribe_file` with a required string `path` |
| `transcribe_file`, `jfk.wav` absolute | 38.8 s | the words; the call started `stt_server`, whose `auto` kept `medium.en` (`predicts 73.1 s … inside 120 s`) and logged `ready in 35.5s` |
| the same, again; then `jfk.wav` relative | 3.4 s, 3.4 s | the words |
| `nope.wav` relative; absolute | 0 ms | `isError: true`, `/tmp/in/nope.wav: No such file or directory (os error 2)` |
| the stereo copy | 1 ms | `isError: true`, `…: need 16-bit mono, got 16-bit x2` |
| 2 s of silence | 5 ms | `(no speech in 2.00s of audio)`, not an error |
| `listen` with no arguments; with `seconds: 5` | 154 ms, 1 ms | `isError: true`, `cannot open the microphone: failed to query input configs: The requested device is no longer available. …`; the first started `mic_server` |

When the client closed stdin, `stt_mcp` logged `client closed the connection` and `done`,
and `stt_server` and `mic_server` kept running. stt/README.md's two blocks now name the
Linux binaries, as `index.html`'s copy already did, with the `.exe` note kept. README.md
said the registration was in stt/README.md "and nowhere else"; it now names the front
page's copy.

### The example lines

A new container after the Quick start (its venv, `stt_server` and `onestt` built), with
`mic_server` built and `jfk.wav` copied as `speech.wav` where each line is typed. As
written before this run:

| line | exit | output |
|---|---|---|
| `python stt/examples/say_transcribe.py speech.wav`; from `stt/`, `python examples/say_transcribe.py speech.wav`; from `audio/`, `python examples/subscribe.py --list` | 127 | `python: command not found` |
| the same with `python3` | 1 | `ModuleNotFoundError: No module named 'websockets'` |
| the same with the Quick start's `.venv/bin/python` | 1 | the same: no line installs `websockets` |
| `python3 stt/examples/transcribe_file.py speech.wav` | 1 | `ModuleNotFoundError: No module named 'numpy'` |

Each line now names the Quick start's venv, `.venv/bin/python` from the root and
`../.venv/bin/python` from `stt/` or `audio/`, after `.venv/bin/pip install websockets`
(websockets 17.4); that venv already holds the worker's `numpy`. As corrected:

| line | exit | time | output |
|---|---|---|---|
| `.venv/bin/pip install websockets` | 0 | 2.2 s | |
| `.venv/bin/python stt/examples/say_transcribe.py speech.wav`, `stt_server` on `base` up | 0 | 1.3 s | `ready  : 16000Hz, language 'en', protocol 1`, the words, `time   : 1202ms` |
| the same with `--no-rate`; with `--url ws://127.0.0.1:8771/ws`; from `stt/` | 0 | 1.2 s each | the words |
| `cargo run --features client --example live_client --manifest-path rust/Cargo.toml -- speech.wav`, from `stt/` | 0 | 9.1 s, 8.0 of it the build | `before : a server is already listening`, the words, `exit   : 0` |
| `say_transcribe.py` with no server | 1 | 0.1 s | `ConnectionRefusedError: [Errno 111] Connect call failed ('127.0.0.1', 8771)`, a traceback |
| `../.venv/bin/python examples/transcribe_file.py speech.wav`, from `stt/`, no model cache | 0 | 41.9 s | `medium.en` downloaded and loaded in the warmup, 36.6 s; the words in 5.1 s |
| `… --model medium.en --compute-type int8 speech.wav` | 0 | 11.9 s | warmup 6.5 s, the words in 5.2 s |
| `… --model auto --answer-within 30 speech.wav` | 0 | 18.7 s | `[STT] auto: 'medium.en' predicts 2.4 s for the longest request (11.0 s of audio), inside 30 s`; the words in 5.1 s |
| `.venv/bin/python audio/examples/subscribe.py --list`, and from `audio/` | 0 | 0.1 s | the `ready` line, then `null`, the one device the container lists |
| `… subscribe.py --seconds 20`, no capture device | 0 | 20.1 s | `error  : cannot open the microphone: …`, then the window waited out and `-- done: 0 speech_start, 0 segments --` |

`subscribe.py` printed the server's refusal of its `subscribe` and then waited out the
window and exited 0, as if it had listened to a quiet room. It now ends on that refusal: in
a new container, `--seconds 20` from the root and from `audio/` exited 1 after 0.09 and
0.07 s with `error  : cannot open the microphone: …` on stderr.

### audio/README.md, with no capture device

No capture device was reachable from the machines these steps run on: the container has
no `/dev/snd`, and the VM Docker runs in has only `seq` and `timer` there and no USB or
sound device on its bus. A new container as above, typed from `audio/`:

| line | exit | time | output |
|---|---|---|---|
| `cargo run --release --features server --bin mic_server --manifest-path rust/Cargo.toml`, then `SIGTERM` | 0 | built in 30.5 s; gone 3 ms after the signal | `input device: null`, `listening on ws://127.0.0.1:41772/ws — the microphone opens with the first subscriber, not now`, the three `[Shutdown]` lines |
| `../.venv/bin/python examples/subscribe.py --list` | 0 | 0.08 s | the `ready` line, `null` |
| `../.venv/bin/python examples/subscribe.py --seconds 20` | 1 | 0.09 s | `error  : cannot open the microphone: failed to query input configs: …` |
| `cargo run --no-default-features --features client --example live_subscriber --manifest-path rust/Cargo.toml`, server up | 1 | 9.6 s, the build | `[Audio] attached to a server speaking protocol 1, 16000Hz, 512 samples/frame`, then `cannot attach: cannot open the microphone: …` |
| the same, no server | 1 | 0.09 s | `cannot attach: no mic server is running at 127.0.0.1:41772 and auto-start is disabled — start one with …` |
| `cargo run --features capture --example live_capture --manifest-path rust/Cargo.toml` | 0 | 9.6 s, the build | `Input devices: null`, the config line, `failed to open the default device: failed to query input configs: …`, and ALSA's `Unknown PCM default` on stderr |
| `cargo run --features capture --example vad_from_wav --manifest-path rust/Cargo.toml -- speech.wav`, the 48 kHz copy | 0 | 19.6 s | `1 ch, 48000Hz, 528000 samples (11.00s) -> 176000 mono samples at 16000Hz`, `SpeechStart` at 0.3 s, `SpeechEnd 192512 samples (12.03s, 0.80s of it pre-roll)` at 12.2 s, `verdict: PASS` |
| the same on the 16 kHz original | 0 | 17.1 s | the same two events and sample count |
| the three examples' own doc lines, from the root | 0, 0, 1 | | as above |

The 48 kHz copy and the original gave the same events and the same 192,512 samples. The
copy is each sample written three times, which the resampler brings back to 176,000
samples. The Tests block did not say that its last two lines attach to a running
`mic_server` and start none; typed with no server, the Python one is a
`ConnectionRefusedError`. It says so now.

Not run, for want of a device: `mic_server` with one subscriber and then two,
`onestt listen` and MCP `listen` on real speech, the device opening with the first
subscriber and closing with the last (the `[Hub] … attached` and `microphone released`
lines), and the `[Mic] Stream config` line that names the capture path a real device
takes. They need a capture device passed through to the machine that runs the container.

### CONTRIBUTING.md: the gate

Each run in a new container, the apt line as root (the image has no `sudo`, which typed as
written exits 127 there) and the rest as `ubuntu`, Rust from rustup's default profile. As
written before this run, with `libasound2-dev` installed and Rust 1.88.0:

| line | exit | output |
|---|---|---|
| `python -m pip install -r stt/requirements.txt pytest` | 127 | `python: command not found` |
| `cargo test -p onestt_server_core`, `cargo test -p audio_core` | 101 | ``error: linker `cc` not found`` |
| `python -m pytest stt/python worker_core/python` | 127 | `python: command not found` |

CONTRIBUTING.md now names a C toolchain, `pkg-config` and the OpenSSL headers beside the
ALSA ones, and on Ubuntu a venv, activated, as the `python` the gate needs, since the Rust
suites spawn a bare `python` for their mock workers as well:

```bash
apt-get install -y build-essential pkg-config libssl-dev libasound2-dev python3-venv
python3 -m venv .venv && . .venv/bin/activate
python -m pip install -r stt/requirements.txt pytest
```

With that, the eleven commands, the clippy line of What CI checks and the
`published_promises` line of Adding a dependency, on Rust 1.88.0 and then, in a new
container, on stable (1.100.1):

| command | 1.88.0 | stable |
|---|---|---|
| `cargo test -p onestt_server_core` | 0, 38 passed, 11.6 s | 0, 38, 11.1 s |
| `cargo test -p onestt_worker_core` | 0, 25, 5.7 s | 0, 25, 5.2 s |
| `cargo test -p audio_core` | 0, 64, 20.8 s | 0, 64, 18.7 s |
| `cargo test -p audio_core --features server` | 0, 82, 17.9 s | 0, 82, 14.6 s |
| `cargo test -p audio_core --no-default-features --features client` | 0, 39, 10.1 s | 0, 39, 9.6 s |
| `cargo test -p stt_core --features server` | 0, 75, 6.5 s | 0, 75, 5.5 s |
| `cargo test -p stt_core --features client` | 0, 63, 3.4 s | 0, 63, 3.1 s |
| `cargo test -p stt_core --features mcp` | 0, 87, 15.5 s | 0, 87, 10.8 s |
| `cargo test -p stt_core --features cli` | 0, 90, 5.7 s | 0, 90, 3.7 s |
| `cargo test -p stt_core --features server,client` | 0, 99, 4.9 s | 0, 99, 2.9 s |
| `python -m pytest stt/python worker_core/python` | 0, 69 passed, 2.6 s | 0, 69, 1.7 s |
| `cargo clippy --workspace --all-features --all-targets -- … -D warnings` | 0, 11.5 s | 0, 7.1 s |
| `cargo test -p stt_core --features client --test published_promises` | 0, 4 | 0, 4 |

With the venv's `bin` taken off `PATH`, leaving Ubuntu's `python3` alone,
`cargo test -p onestt_worker_core` exited 101: four tests of `cancel.rs` failed with
`the mock worker did not start — is python on PATH?`. `cargo install --locked cargo-deny`
on stable installed cargo-deny 0.22.2 in 60.7 s, and
`cargo deny check bans licenses sources` exited 0 with `bans ok, licenses ok, sources ok`
and the `no-license-field` and `duplicate` warnings `deny.toml` explains. CONTRIBUTING.md
now says how to install cargo-deny, which no toolchain carries, and that a minimal rustup
profile needs `rustup component add clippy`. One toolchain's `target/` for the gate took
about 8.5 GB here; two in one container ran the VM's disk out at the second's tenth command,
which is why stable ran in a container of its own.

### docs/release.md: the Linux leg and the unpacked archive

A new container with README.md's packages for building `mic_server` (`build-essential
libasound2-dev libssl-dev pkg-config`) and Rust stable, 1.100.1, the host triple
`x86_64-unknown-linux-gnu`. docs/release.md's local block, as written before this run, typed
whole from the root:

| line | exit | output |
|---|---|---|
| the two `cargo build --release --locked …` | 0 | 29.5 s and 12.3 s |
| the listing | 0 | `libstt_core.rlib` 2,826,898, `mic_server` 33,736,440, `onestt` 5,557,320, `stt_mcp` 7,984,040, `stt_server` 5,039,248, and no shared object |
| `cp target/release/{stt_server,stt_mcp,onestt,mic_server}.exe "$dir/"` | 1 | `cannot stat 'target/release/stt_server.exe'`, and the other three |
| `cp target/release/DirectML.dll "$dir/"` | 1 | `cannot stat` |
| `powershell -NoProfile -Command "Compress-Archive …"` | 127 | `powershell: command not found` |
| `sha256sum "$dir.zip" > "$dir.zip.sha256"` | 1 | `No such file or directory`, leaving an empty `.zip.sha256` |

The block was the Windows leg with the Linux differences in comments. It is now
`release.yml`'s own lines for either leg, with `GITHUB_REF_NAME` and `RUNNER_OS` set at
its top, and a sentence for what a clean Ubuntu needs beyond the workflow's one apt line.
As corrected, in the same container after the first run's staging was removed, typed
whole with `RUNNER_OS=Linux`:

| line | exit | output |
|---|---|---|
| the two builds | 0 | already built: `Finished` in 0.06 s each |
| the staging | 0 | the four binaries and `LICENSE`, `README.md`, `THIRD_PARTY_NOTICES.md` in `onestt-v0.1.0-x86_64-unknown-linux-gnu/` |
| the pack and checksum | 0 | `onestt-v0.1.0-x86_64-unknown-linux-gnu.tar.gz`, 18,585,529 bytes, `2d2b7cc8…1bfe`; `sha256sum -c` of the `.sha256`: `OK` |

`Cargo.lock` hashed the same before and after the `--locked` builds, and `.gitignore`'s
`/onestt-v*` covers the directory, the archive and its checksum (`git check-ignore`).

The archive unpacked in `/opt` of a new ubuntu:24.04 holding no checkout, run as `ubuntu`:

| | with `libasound2t64` | bare |
|---|---|---|
| `onestt --version` | `onestt 0.1.0`, exit 0 | the same |
| `stt_server` | exit 1: `no worker script at /opt/u/onestt-v0.1.0-x86_64-unknown-linux-gnu/python/worker_stt.py: set module_dir in …/stt_server.toml or STT_SERVER__MODULE_DIR in the environment, to the checkout's stt/ directory — the one holding python/worker_stt.py` | the same |
| `mic_server`, then `SIGTERM` | `config /opt/u/…/mic_server.toml`, the framing line, `input device: null`, `listening on ws://127.0.0.1:41772/ws`, then the three `[Shutdown]` lines; exit 0 | `error while loading shared libraries: libasound.so.2: cannot open shared object file: No such file or directory`, exit 127 |

`objdump -T` and `readelf -d` on the four: each requires `GLIBC_2.34` at most. The three
`stt_core` binaries hold weak references up to `GLIBC_2.39` and need `libgcc_s`, `libm`,
`libc` and the loader. `mic_server` holds none past 2.30 and adds `libstdc++.so.6` and
`libasound.so.2`. That is what What the Linux archive needs states. No tag was made and
nothing was pushed.

## A stop ends each session with a close frame (2026-12-03)

The defect recorded under Racing, killed and stopped servers, fixed: each server's serve
task waits for its WebSocket sessions through `server_core::Sessions`, and each session
ends on the stop with a close frame, code 1001 (axum's `close_code::AWAY`), after the
request it is running. The binaries are `cargo build --release` of the tree holding that fix, in the
`onestt-leg` image (`sha256:3fb15a0dbd16`, Ubuntu 24.04.5, Rust 1.99.1, 8 CPUs).

`stt_server` ran with `stt/rust/tests/mock_worker_stt.py` as the `python/worker_stt.py` of
the directory `STT_SERVER__MODULE_DIR` named, `STT_SERVER_CONFIG` naming no file, on its
default port, each answer held by `MOCK_STT_HOLD_S`. The client was
`onestt transcribe one_second.wav`, a second of 16 kHz silence the run wrote. `mic_server`
ran with `MIC_SERVER_CONFIG` naming no file, and its one session was a WebSocket handshake
over a raw socket that read `ready` and never subscribed. Each stop was a `SIGTERM` the
script sent once the log showed the request's `recv` line or the session's `connected`
line. Times are from the signal, read off the log's own timestamps. The script driving the
runs stays outside this repository.

| case | the client | the server's log, from the signal |
|---|---|---|
| `SIGTERM` to `stt_server` mid-request, `MOCK_STT_HOLD_S=3` | exit 0 at +2.993 s, printing `heard 16000 samples at 16000Hz` | `stop signal — closing sessions` +0.004 s; `sent 30 chars — 0ms queued + 3000ms model` +2.992 s, then `client disconnected` and `sessions closed` 0.1 ms later, `worker stopped` and `done` at +2.992 s; exit 0 |
| the same, `MOCK_STT_HOLD_S=30` | exit 1 at +20.003 s: `STT server connection failed: WebSocket protocol error: Connection reset without closing handshake` | `stop signal — closing sessions` +0.000 s; `sessions still open after 10s — continuing` +10.001 s; `a transcription still holds the worker after 10s — exiting without stopping it` and `done` +20.002 s; exit 0 |
| `SIGTERM` to `mic_server`, one session open and not subscribed | a close frame at +0.2 ms: code 1001, reason `the server is stopping` | `stop signal — closing sessions`, `[Session] … disconnected`, `sessions closed` and `done`, all within 0.2 ms; exit 0 at +1 ms |

Against the row for `SIGTERM` to `stt_server` mid-request above, `sessions closed` now comes
after the answer's `sent` line, and the client prints the words at exit 0 where it read a
reset at exit 1. `onestt` exits on its answer, so it did not read the close frame sent after
it. `a_stop_answers_the_request_in_flight_then_closes_every_session` in
`stt/rust/tests/end_to_end_mock.rs` reads that frame. A transcription held past both waits
runs out the session wait at 10 s, which the log says, and the worker wait at 20 s. The
process then exits with that session open, and its client reads the reset, as
`stt/README.md` says for a transcription that outlasts the grace.

## The probe takes nothing another account owns (2026-12-03)

The module probe walked from the running executable up to the filesystem root. It took
the first directory holding a module's marker, and the first config file of the module's
name, because the file was there. A binary with no checkout above it, an unpacked archive
or a copy under `/tmp`, reached `/tmp`, where every account can create `stt/` or `audio/`.

The probe now judges who owns what it takes. An entry another account created is that
account's, so it is refused. `/tmp` is root's, and every account writes into it, so an
entry root owns counts only with neither the group nor the other write bit set, whoever
runs; `/`, `/home` and `/usr/local/bin` pass. Windows has no write bits beside the owner,
so the owner SID decides, as git's check of whether a repository is the user's does: this
account, LocalSystem or BUILTIN\Administrators. The walk ends at the first ancestor
refused, and a module root, a config file and a server binary a client probes for count
only when every entry from the directory they were found in down to them passes.
[server_core/README.md](../server_core/README.md#finding-a-module-from-a-working-directory-that-is-nothing-to-do-with-it)
states the rule. The tests in `server_core/rust/src/module.rs` hold it, starting with
`a_module_another_account_owns_is_passed_over`. The Windows arm is compiled and linted
for `x86_64-pc-windows-msvc` on Linux, and its first run is CI's `windows-latest` leg.

The run, in the `onestt-leg` image (`sha256:3fb15a0dbd16`, Ubuntu 24.04.5, Rust 1.99.1),
as root. A second account, uid 2000, created three files, `/tmp` being root's with mode
1777 and each entry uid 2000's with mode 755 or 644:

* `/tmp/stt/python/worker_stt.py`, which writes the uid it runs as into
  `/tmp/planted_worker_ran`;
* `/tmp/stt/stt_server.toml`, `python_exe = "/usr/bin/python3"`;
* `/tmp/audio/mic_server.toml`, `host = "0.0.0.0"`.

`stt_server` and `mic_server` are `cargo build --release` of the tree before this change
and of the tree with it, each pair copied into a directory uid 1000 owns, `/tmp/m/base/`
and `/tmp/m/new/`, mode 755. Each ran as uid 1000 from `/`, with no environment but
`PATH` and `HOME`, and took a `SIGINT` 4 s after it started. The script stays outside
this repository.

| binary | exit | the log |
|---|---|---|
| before, `stt_server` | 0 | `module /tmp/stt \| worker /tmp/stt/python/worker_stt.py \| config /tmp/stt/stt_server.toml`, `stt_server listening on ws://127.0.0.1:8771/ws (warming)`, then `worker exited before its hello line: /tmp/stt/python/worker_stt.py`. `/tmp/planted_worker_ran` read `uid 1000` |
| after, `stt_server` | 1 | `module /tmp/m/new \| worker /tmp/m/new/python/worker_stt.py \| config /tmp/m/new/stt_server.toml`, then `no worker script at /tmp/m/new/python/worker_stt.py: set module_dir in /tmp/m/new/stt_server.toml or STT_SERVER__MODULE_DIR in the environment, to the checkout's stt/ directory — the one holding python/worker_stt.py`. No `/tmp/planted_worker_ran` |
| before, `mic_server` | 0 | `config /tmp/audio/mic_server.toml`, then `mic_server listening on ws://0.0.0.0:41772/ws — the microphone opens with the first subscriber, not now` |
| after, `mic_server` | 0 | `config /tmp/m/new/mic_server.toml`, an absent file, then `mic_server listening on ws://127.0.0.1:41772/ws — the microphone opens with the first subscriber, not now` |

Before the change, `stt_server` ran the other account's script as uid 1000, with the
interpreter that account's config named, and `mic_server` put the microphone on every
interface. After it, `stt_server` refuses before its bind, as an installed binary with no
checkout does, and `mic_server` runs on its compiled defaults.

## A started server holds none of its caller's handles (2026-12-03)

Reported on Windows, on the 1.0.0 tree. Python's `subprocess` with `stdout=PIPE` ran
`onestt transcribe` on a second of silence with no server running: `onestt` exited 0 after
76.7 s, and 15 s later the pipe had still not reached EOF. From cmd, `> listen.txt` left the
file "being used by another process" while `stt_server` and `mic_server` ran.

The bring-up gave the server the null device and its log as its three streams, and on Unix
that is all it gets: std opens every descriptor close-on-exec and puts those three over the
child's 0 to 2. On Windows std's spawn calls `CreateProcessW` with `bInheritHandles` set and
no handle list, so the child also receives every inheritable handle of its parent
([rust-lang/rust#54760](https://github.com/rust-lang/rust/issues/54760)). A client's own
stdin, stdout and stderr are inheritable, because it inherited them from its caller. So
`stt_server` held the write end of the caller's pipe, passed it on to its Python worker,
and the caller's read waited for the server to exit. `ensure_started` now clears the
inherit flag on the client's three standard handles before the spawn
([server_core/README.md](../server_core/README.md#the-two-rules-this-crate-exists-to-hold)
says what that leaves).

On Linux, in the `onestt-leg` image (`sha256:3fb15a0dbd16`, Ubuntu 24.04.5, Rust 1.99.1), a
debug `onestt transcribe` of a second of silence, with no server running and the mock
worker as the module's `python/worker_stt.py`, exited 0 at 0.32 s, and its piped stdout and
stderr reached EOF by the exit. The `stt_server` it started held `/dev/null` and its log as
fds 0 to 2, beside its own sockets and worker pipes, and its worker held its two pipes to
`stt_server` and the log: none of the caller's pipes. With stdout redirected into a file,
neither process held the file.

`server_core/rust/tests/caller_stdio.rs` starts itself as a client with its three streams
piped, and the client starts it as the server through `ensure_started`. Nothing listens
for that server, so the start gives up after 2 s while the server runs on. The test then
requires the client's stdout and stderr to reach EOF within 15 s of the client's exit, and
a write to its stdin to fail, while the server runs. Its runs in the same image:

| the spawn in `ensure_started` | result |
|---|---|
| the tree before the fix | pass, 2.21 s |
| a temporary edit giving the server the caller's stdout | fail at 17.25 s: `the caller's stdout was still open 15s after it exited: the started server holds it` |
| a temporary edit giving the server the caller's stdin | fail at 2.21 s: `a write to the caller's stdin went through after it exited: the started server holds its read end` |
| the fix | pass |

Linux passes before and after, as the probe above says it must, and the two edits show the
test fails where a server holds a caller's stream. The Windows arm is compiled and linted
for `x86_64-pc-windows-msvc` on Linux; its first run, and the test's first run against the
leak it was written for, is CI's `windows-latest` leg.

## Cargo 1.100 breaks the ort build on Windows (2026-12-04)

The first CI run of the public tree failed on `windows-latest` at its first compiling step,
on Rust 1.100.0, while the Linux leg and `cargo deny` passed. `ort-sys` 2.0.0-rc.10, which
`voice_activity_detector` 0.2.1 pins exactly, takes `OUT_DIR.ancestors().nth(3)` as the
target directory and copies `DirectML.dll` into it and into its `examples/` and `deps/`.
Cargo 1.100 puts a package's script output one directory deeper,
`target/<profile>/build/<package>/<hash>/out`, so that directory is `target/<profile>/build`,
which has no `examples/`, and the build script panics at `build.rs:126` with "The system
cannot find the path specified". On Linux the script copies nothing.

Reproduced on a Windows laptop: `cargo +1.100.0 build --release --features server --bin
mic_server --manifest-path audio/rust/Cargo.toml` fails the same way, and the same tree
builds on 1.94.0 there and on 1.99.1 in a container. `voice_activity_detector` has no
release past 0.2.1, so moving `ort` means replacing that crate. Until then
`rust-toolchain.toml` pins 1.99.1, the toolchain the 1.0.0 gate passed on, and rustup
builds every checkout with it. The `rust-version` floor stays 1.88. With the pin, rustup
installed 1.99.1 by itself on the laptop and in the container, and the full gate passed on
both.

## Silero on ort 2.0.0-rc.15, for Cargo 1.100's build directory (2026-12-04)

On the 1.0.0 tree the Windows job of CI run 47332504670 failed at its first step that
compiles, clippy's `incompatible_msrv` line, with exit 101; the Linux job passed. Cargo
1.100 puts a build script's output one directory deeper: a check of `audio_core` gave
`OUT_DIR` as `target/<profile>/build/ort-sys/<hash>/out` on Rust 1.100.0, where 1.99.1 gave
`target/<profile>/build/ort-sys-<hash>/out`. `ort-sys` 2.0.0-rc.10, which
`voice_activity_detector` 0.2.1 pinned exactly, goes three directories up from `OUT_DIR` for
the directory to place `DirectML.dll` in, then into its `examples` and `deps`. Under the new
layout that is `target/<profile>/build`, which has no `examples`, and the symlink's
`unwrap()` panics (its build.rs, line 129; on a Windows host the copy fallback's, line
126). `ort-sys` 2.0.0-rc.15 goes up three, or four where the directory two up is named
`ort-sys`, so it finds `target/<profile>` under either layout.

`voice_activity_detector` has no release after 0.2.1, so `RustVad` runs Silero on `ort`
directly (`audio/rust/src/vad.rs`), with the model bytes that crate embedded, now
`audio/rust/src/silero_vad.onnx`, and the session it built: one per process, one intra-op
and one inter-op thread, graph optimisation `All`. That is `ORT_ENABLE_ALL`, the level
rc.10's `Level3` passed; rc.15's `Level3` is `ORT_ENABLE_LAYOUT`. `ort` 2.0.0-rc.15 declares
Rust 1.92, which is the floor now, and brings ONNX Runtime 1.31.0 where rc.10 brought
1.22.0. With `ort` moved, the 1.99.1 pin of
[the section above](#cargo-1100-breaks-the-ort-build-on-windows-2026-12-04) has gone:
the tree has no `rust-toolchain.toml`, so rustup builds it on the toolchain it has.

The check, in `rust:1-trixie` (`sha256:8fc1fffca677`, 8 CPUs) as root, each tree extracted
from git into the container, the toolchains from rustup:

| tree | Rust | `cargo check --locked -p audio_core --features server --target x86_64-pc-windows-msvc` | where `DirectML.dll` landed, under `target/x86_64-pc-windows-msvc/` |
|---|---|---|---|
| 1.0.0, `ort-sys` rc.10 | 1.100.0 | 101 after 15.9 s: `failed to run custom build command for ort-sys v2.0.0-rc.10`, the panic at build.rs 129:66 | `debug/build/` alone |
| 1.0.0 | 1.99.1 | 0, 10.9 s | `debug/`, `debug/deps/`, `debug/examples/` |
| this change, `ort-sys` rc.15 | 1.100.0 | 0, 12.2 s | `debug/` alone |
| this change | 1.92.0 | 0, 9.9 s | `debug/`, `debug/deps/`, `debug/examples/` |

The check runs the build script on Linux, so it takes the script's Unix branch and links
nothing. The placed `DirectML.dll` hashes to `9c9e6d82…2da1`, the file rc.10's archive
carried too, version 1.15.4.0.

**The probabilities.** One probe, built twice in release in the `onestt-leg` image
(`sha256:3fb15a0dbd16`, Rust 1.99.1): against the 1.0.0 tree's `audio_core`
(`voice_activity_detector` 0.2.1, ONNX Runtime 1.22.0) and against this change's (1.31.0).
Each fed every 512-sample frame of whisper.cpp's `jfk.wav`, 344 frames with the last one
padded, to one `RustVad::new(16000, 512, 0.5)` in order:

| | ONNX Runtime 1.22.0 | 1.31.0 |
|---|---|---|
| frames above 0.5 | 205 | 205 |
| lowest, highest | 0.004385, 0.997408 | 0.004385, 0.997408 |

The largest difference of one frame is 2.98e-7 (frame 115, 0.709365 under both), the mean
4.5e-8, and 165 frames agree to nine decimals. No frame's decision at `AudioConfig`'s 0.5
differs: on this recording, the thresholds and timings calibrated on 1.22 read the same on
1.31.

**The cost of a frame.** The method of
[the 2026-12-02 section](#a-silero-frame-costs-about-50-us-2026-12-02): 100 calls of
`RustVad::predict` to warm, then 2000 timed, on one frame of 512 samples of uniform noise.
Each run is a process of its own, the two builds alternating, in one container at a load
average of 1.77:

| run | 1.22.0 mean | median | 99th percentile | 1.31.0 mean | median | 99th percentile |
|---|---|---|---|---|---|---|
| 1 | 54.5 us | 51.5 us | 85.7 us | 51.1 us | 48.1 us | 82.7 us |
| 2 | 51.4 us | 48.4 us | 86.8 us | 51.5 us | 48.3 us | 85.9 us |
| 3 | 53.9 us | 51.0 us | 85.2 us | 50.8 us | 47.9 us | 82.3 us |
| 4 | 54.3 us | 48.8 us | 121.1 us | 52.9 us | 49.1 us | 87.0 us |

About 50 us still, on either runtime.

**The Linux release builds.** `release.yml`'s two builds as written, in `rust:1-trixie` with
`libasound2-dev`, on its stable, Rust 1.100.0: exit 0 after 21.0 and 9.0 s. The listing
step printed (mode, size, name):

```
drwxr-xr-x     4096 build
drwxr-xr-x     4096 examples
drwxr-xr-x     4096 incremental
-rw-r--r--  2909646 libstt_core.rlib
-rwxr-xr-x  37457440 mic_server
-rwxr-xr-x   5642632 onestt
-rwxr-xr-x   8023824 stt_mcp
-rwxr-xr-x   5123088 stt_server
```

No shared object, and under the new layout no `deps` directory. `readelf -d` gives
`mic_server` `libstdc++.so.6`, `libasound.so.2`, `libgcc_s.so.1`, `libm.so.6`, `libc.so.6`
and the loader, the list the 1.0.0 tree's `mic_server` gives built in the same container,
at 33,886,440 bytes: ONNX Runtime 1.31 adds 3,571,000 bytes, 10.5 %. The three `stt_core`
binaries need `libgcc_s.so.1`, `libm.so.6`, `libc.so.6` and the loader.

**The floor.** The four build lines of README.md's Install, as written, on Rust 1.92.0 from
rustup, in a fresh copy of the tree in the same container: exit 0 for each, after 10.8,
14.8, 6.8 and 6.9 s, with the registry and the ONNX Runtime download already in the
container from the builds above. `Cargo.lock` was left as it was, and `target/release`
held `stt_server` 4,999,888 bytes, `stt_mcp` 7,578,424, `onestt` 5,454,232 and `mic_server`
37,352,608, with no shared object beside them.

**Windows.** On the Windows laptop of the microphone runs (Windows 10.0.26300), with the
COM hold of
[the section below](#cpals-device-enumerator-dies-with-the-first-thread-that-asks-2026-12-04)
in the tree, on Rust 1.100.0: the four build lines of README.md's Install exit 0, `ort`
places `DirectML.dll` in `target/release/` beside `mic_server.exe`, which starts and
listens, and `onestt --version` answers `onestt 1.0.2`. The twelve lines of
CONTRIBUTING.md's gate ran green with `target\debug` on `PATH`, and
`cargo test -p audio_core` passed its 67 without it too, the laptop having a
`DirectML.dll` in System32. `vad_from_wav` over a 27.75 s synthetic speech file gave the
nine events and segment lengths the 1.0.0 tree gives on 1.94.0, and on 1.94.0 this tree
builds `mic_server` with the DLL beside it. The probes, the inputs and every output stay
outside this repository.

## cpal's device enumerator dies with the first thread that asks (2026-12-04)

The first GitHub run of the Windows suites, on 1.0.1, crashed `cargo test -p audio_core`
with `STATUS_ACCESS_VIOLATION` (0xc0000005) after 18 of its 67 tests had passed. Among
them was `capture::tests::start_on_a_missing_device_reports_no_input_device`, the first
test to ask cpal for a device. Run one test at a time on the same runner, the binary
crashes in `mic::tests::list_devices_does_not_panic`, the next test to ask. The same
binary passed 30 runs of 30 on a Windows laptop with audio devices, and 15 of 15 there
with the Windows Audio and Audio Endpoint Builder services stopped.

cpal 0.17.3 builds its `IMMDeviceEnumerator` once per process (`ENUMERATOR`, a `OnceLock`
in `src/host/wasapi/device.rs`), inside the single-threaded apartment a thread-local in
`src/host/wasapi/com.rs` opens on the asking thread and closes with `CoUninitialize` when
that thread exits. Each test runs on a thread of its own, so the first device test's
thread exits with what can be the process's last COM apartment, and the next test calls an
enumerator COM no longer keeps loaded. Why the laptop does not crash is not known.

`mic` takes one hold on the process's multithreaded apartment (`CoIncrementMTAUsage`)
before its first cpal call and never releases it, so COM stays loaded for the process
whichever thread asks for a device and whenever it exits. On GitHub's Windows runner the
hold alone decides it: without it `cargo test -p audio_core` crashed 10 runs of 10, on
1.0.1 and on 1.0.2, and with it passed 10 of 10 on both.

---

## Gotchas

1. **`ort` puts a runtime library beside the artifact** (`DirectML.dll` on Windows), and
   `mic_server` is the only binary here that needs it. Measured 2026-09-07, on Windows 11,
   by copying the release build into a directory of its own and subscribing to it with
   `audio/rust/examples/live_subscriber.rs`:
   * `mic_server.exe` names `DirectML.dll` in its **import table** (29 load-time imports,
     that one among them), so the loader resolves it before `main`. A copy that finds none
     does not start, prints no log line and leaves no exit message. The pair in a temp
     directory loaded the shipped 1.15.4 and built the VAD normally.
   * **The binary alone also worked**, which is the trap: Windows 11 ships a DirectML of its
     own, and the process loaded `C:\WINDOWS\SYSTEM32\DirectML.dll` (1.15.5) instead. The
     version an operator gets is then the OS's, and depends on the machine. A file named
     `DirectML.dll` in the app directory that is not one wins outright, and the process dies
     in the loader.
   * So keep them together, or ship the pair. The three `stt_core` binaries (`stt_server`,
     `stt_mcp`, `onestt`) link no ONNX and have 11 load-time imports each, none of them
     DirectML. They can be copied anywhere, which is why `cargo install` works for those
     three and not for `mic_server`.
   * **Linux has no sidecar.** `ort` placed nothing beside the Linux release build, measured
     2026-11-07 in an ubuntu:24.04 container;
     [docs/release.md](release.md#what-the-linux-archive-needs) has the listing and the
     libraries `mic_server` asks of the machine instead.
   * **A test binary has no DLL beside it from Rust 1.100 on.** Cargo 1.100 runs it from
     `target/<profile>/build/<package>/<hash>/out/` (measured 2026-12-04 with
     `cargo test -p audio_core --no-run`), where 1.99 ran it from `target/<profile>/deps/`,
     and `ort` 2.0.0-rc.15 places the DLL in `target/<profile>/` alone under the new layout
     ([the 2026-12-04 section](#silero-on-ort-200-rc15-for-cargo-1100s-build-directory-2026-12-04)).
     `mic_server_log` is unaffected: it starts `CARGO_BIN_EXE_mic_server`, which is in
     `target/<profile>/` beside the DLL. The other test binaries load the `DirectML.dll` of
     System32: `windows-latest` has one (10,239,288 bytes, listed 2026-12-04), and so does the
     laptop, so `ci.yml` sets no `PATH` for it. A Windows without one runs them with
     `target\debug` on `PATH`.
2. **A running server holds its own `.exe` open.** On Windows a rebuild then fails with
   `Access is denied` instead of serving stale code. `stt_mcp.exe` is held by every MCP
   client session that started it, so rebuilding it means closing or re-pointing those
   sessions.
3. **The Python worker is read from source at spawn; the Rust host is compiled.** A change to
   `worker_stt.py` is live on the next worker start, a change to the host only after a
   rebuild. When a change "did nothing", check for build skew between the two halves first.
4. **An empty transcript is not an error, on any hop.** A hop is one leg of a request
   between two processes: the worker pipe, the STT socket or an MCP call. `ok: true` with
   no text is a quiet room. A crashed worker is respawned and the request retried, and the
   fresh process loads its model inside that retry. A worker whose transcriber was never
   built answers `ok: false` with "STT not available"; without the `error` field, that
   worker would answer *silence* and the host would report the module as healthy.
5. **`min_audio_samples` is declared and not enforced.** `mic_server` publishes it in
   `ready` and drops nothing on it; the consumer that pays for the next step checks it. A
   subscriber that skips the check pays a transcription for a click on the desk.
6. **The two tree-scanning guardrails assert on directory names.** The console-hiding scan
   reads the workspace roster, and the module probe looks for `stt/` and `audio/` by name,
   so moving or renaming a module directory fails them; a move has to update both.
7. **`listen` records the room**, and a user-scope MCP registration gives it to every
   session of that account on the machine. The module doc of `stt/rust/src/listen.rs` states its bounds;
   read it before registering one.
