# The three protocols

Sound crosses three different wires here.

* **The STT socket**, between a client and `stt_server`. JSON text frames (WebSocket
  frames, each holding one whole message) both ways, and one binary frame of PCM from the
  client. `stt/rust/src/protocol.rs` is the definition:
  `ClientFrame` and `ServerFrame` are the two enums, and serde makes this document's
  spelling and the code's the same.
* **The audio socket**, between a subscriber and `mic_server`. JSON text frames both
  ways, and one binary frame of PCM from the server. `audio/rust/src/protocol.rs` is the
  definition, with the same two enum names in it.
* **The worker pipe**, between a Rust host, the process that spawns the worker
  (`stt_server` here), and the Python process that holds the model.
  JSON lines on stdin and stdout. `worker_core/python/worker_proto.py` is the Python half;
  `worker_core::PythonWorker` is the host half, and `stt/rust/src/pipeline.rs`
  (`WorkerRequest`, `WorkerReply`) is what an STT request looks like on it.

Server and clients read and write the same types, so a field name cannot differ between
them.

## Versions

All three carry a version, all three are at **1**, and each is announced unprompted in the
first thing the answering side says:

| protocol | where the number is declared | who checks it |
|---|---|---|
| STT socket | `ready.protocol` (`stt_core::protocol::PROTOCOL`) | `SttClient`, on connect |
| audio socket | `ready.protocol` (`audio_core::protocol::PROTOCOL`) | `AudioSubscription`, on attach |
| worker pipe | `hello.protocol` (`worker_core::PROTOCOL`, `worker_proto.PROTOCOL`) | `PythonWorker::hello`, at spawn |

The three numbers move independently. On the two sockets, a client refuses a version it
does not speak, naming both numbers, instead of holding a socket it half understands. On
the pipe the version is a hard gate (the host refuses any other number at spawn, `0`
included): both sides ship in one repository, so a mismatch means a stale process.

`protocol: 0` means *the other side predates the field*, and both sockets accept it. A
reader that knows what `1` promised can then tell a server too old to have a field from one
that omitted it.

Everything else is additive. On the two sockets a frame of an unknown `type` is ignored (one
bad frame does not close a connection): `stt_server` and `mic_server` log it as a warning,
and a client skips it. On the worker pipe a request of an unknown `type` is answered with an
`error` and a `done`, and a reply line the host cannot read is a protocol fault. Unknown
fields are ignored on all three. A field that is present but unreadable reads as absent
where its `protocol.rs` gives it a tolerant reader, so a request in flight is not refused
over a field with a sensible default; on the STT socket `language`, `text` and `message`
read as the empty string instead, and on the audio socket an `error.message` that is not a
string reads as absent, so the `error` still reaches the request waiting on it. A field
with no tolerant reader fails its whole frame, and `ready.protocol` has none on either
socket, since a version that cannot be read cannot be checked. **A client refuses a
`ready` it cannot read as it refuses a version it does not speak**, on both sockets: a
greeting that does not arrive within 10 s, is not JSON, is not a `ready`, or has a field
of the wrong type with no tolerant reader (`sample_rate` or `protocol` on the STT socket,
any field on the audio socket) is a failed connection.

---

# The STT socket

`/ws` on the address `SERVER_ID` declares in `stt/rust/src/config.rs`;
[stt/stt_server.toml](../stt/stt_server.toml) says how to move it. One connection may carry
any number of transcriptions, one at a time, and the server serves several connections at
once. They share one worker, locked per request, so a second client's audio waits at that
lock and never reaches a worker in the middle of another transcription.

**A handshake carrying an `Origin` header is answered 403 and never upgraded.** A browser
sends that header on every WebSocket handshake and no client of this socket sends one, so
it marks a web page reaching the server through a browser on this machine.

**A server told to stop answers the transcription in flight, then ends each connection
with a close frame, code 1001** (going away). A request whose audio had not been read when
the stop came gets the close frame instead of an answer. A transcription that outlasts
`server_core::SHUTDOWN_GRACE_S` may instead end with the process, and no close frame.

**Text frames are JSON objects with a `type`. The binary frame is audio**: int16 mono
little-endian at the rate the header states, sent right after its header. The audio is one
message of at most `stt_core::protocol::MAX_PCM_BYTES`, which is also the largest frame the
server reads, so it is sent as one frame; a frame or a message over it ends the connection.

## Server to client: the greeting

```json
{"type":"ready","sample_rate":16000,"language":"en","protocol":1}
```

`sample_rate` is the rate the server wants a client to capture at, and `language` is what
the model is asked for. Both are the server's: the process that transcribes decides them,
and a client keeps no copy. A `ready` that states neither reads as this module's defaults,
not as zero.

## Client to server: two verbs

```json
{"type":"transcribe","sample_rate":16000,"turn":"t-1a2-7"}   // both fields optional
<binary frame>                                               // int16 mono PCM LE
{"type":"stop"}
```

There is no cancel: a transcription is one bounded call the caller is waiting on.

* **`sample_rate` absent = the rate `ready` declared.** Any other rate from 8000 through
  192000 Hz (`SAMPLE_RATES` in `stt/rust/src/bin/stt_server.rs`) is resampled by the
  worker, so sending 48 kHz is legal and costs a resample. A rate outside that range is
  answered with an `error` frame naming the rate and the range, and the audio reaches no
  worker; a rate too large for 32 bits is answered the same way, named as 4294967295.
  Stating a rate the audio is not at produces a transcript of the wrong sound.
* **`turn` is the caller's correlation handle**, echoed back onto the reply unchanged. A
  client that states neither field sends exactly `{"type":"transcribe"}`: a field it did
  not set is not written, because a `null` `sample_rate` would read as a rate.
* **The clock starts at the audio, not at the header.** A transcribe request is a request
  once its samples have arrived.
* **`stop` ends the session and the server keeps its worker**, for the next client.

## Server to client: the answer

```json
{"type":"text","text":"what was said","turn":"t-1a2-7","t_recv":1757060138752,"t_sent":1757060140008}
{"type":"error","message":"transcription failed: ...","turn":"t-1a2-7","t_recv":...,"t_sent":...}
```

**An empty `text` is a valid answer, not an error.** A room with nobody talking in it
transcribes to nothing, and a caller waiting on this reply gets silence, not an exception.
`error` means one of four things: the worker could not be started or the model could not
be loaded (`STT unavailable`), the header stated a rate outside the range above, the
worker failed or timed out on this audio (`transcription failed: ...`), or audio arrived
with no `transcribe` header before it. A text frame that is not JSON, or whose `type` is
neither verb, is logged by the server and gets no reply. A transcription that could not
happen is always an `error` frame, never an empty `text`. An `error` with no message is
still an error.

`turn`, `t_recv` and `t_sent` are **not part of the frame**. `server_core::timing` adds
them to the JSON beside the payload, never inside it, so a timestamp cannot end up in a
transcript. This socket is the one in this tree that carries them: the audio socket has
none, and `mic_server` stamps nothing. A frame parses the same with or without them.

`turn` lets one turn's lines be found in several processes' logs. `t_recv` and `t_sent` are
epoch millis around what **this server** did: a client can time its own round trip, but
only the server knows how much of it was the audio waiting behind another client's
transcription. Measured live on a warm server: 851 ms round trip, 850 ms of it inside the
server, 1 ms everywhere else.

## A refusal on the STT socket

```
the STT server speaks protocol 2 and this client speaks 1 — the two were built from
different checkouts
```

`SttClient::connect` returns that instead of a session. It names both numbers because
either side may be the old one, and it names the cause because both halves ship together.
A greeting it cannot read is refused the same way, as
`the STT server's greeting could not be read: ...`, naming what came instead of a `ready`.

---

# The audio socket

`/ws` on the address `SERVER_ID` declares in `audio/rust/src/config.rs`;
[audio/mic_server.toml](../audio/mic_server.toml) says how to move it. **Starting the
server does not open the microphone**: the device opens with the first subscriber and
closes with the last. **A handshake carrying an `Origin` header is answered 403**, for the
reason the STT socket refuses it, so no web page subscribes to the microphone.

**A server told to stop ends each connection with a close frame, code 1001**, then
releases the device. A segment or a reply queued behind the stop is not sent. A subscriber
that stopped reading holds its connection until `server_core::SHUTDOWN_GRACE_S` runs out,
and the device is released all the same.

## Server to client: `ready`, the framing contract

```json
{"type":"ready","sample_rate":16000,"channels":1,"sample_width":2,"frame_samples":512,
 "preroll_frames":25,"min_audio_samples":1600,"vad_silence_ms":1500,
 "vad_min_speech_ms":300,"vad_speech_threshold":0.5,"protocol":1}
```

**`ready` is the one declaration of the framing.** A subscriber adopts these numbers
(`Ready::framing`) and keeps no copy: the process that opens the device decides what a
frame is, how much lead-in a segment carries and how long a silence ends one. That frame is
a VAD frame, the `frame_samples` samples the VAD judges at once, and a segment is one
utterance, or a piece of a long one.

`channels` and `sample_width` are decode instructions, not knobs: they say a segment is
mono int16. A subscriber decodes every segment as mono int16 and logs a warning when the
greeting says otherwise, since stereo or 8-bit audio read as mono int16 would come out as
noise or half-speed speech. Every field has a
default, so a greeting that states none of them reads as this module's own calibration,
not as zeroes.

## Client to server: six verbs

```json
{"type":"subscribe","device":"Headset"}    // device optional; honoured only if the mic is closed
{"type":"unsubscribe"}                     // detach, without ending the session
{"type":"list_devices"}
{"type":"set_device","device":"Headset"}   // "" or null = the system default
{"type":"stop"}
{"type":"so_far"}                          // the utterance in progress; subscribed only
```

`""`, `"  "`, `null` and absent all mean *the system default*: a settings panel that clears
its device box sends one of the first three. Unlike the STT socket, `device` is written
even when it is `None`, because "the system default" is a choice the client states.

**A later subscriber's device request is not honoured.** There is one microphone: the
first subscriber's choice stands until a `set_device` moves it for everybody, so the
client that sent `set_device` is the one that remembers the choice.

**A `set_device` that can open neither the device it names nor the one the microphone was
on ends every subscription.** The asker is answered with an `error` frame, and the server
closes the socket of every subscribed session, the asker's included where it is
subscribed, after the frames queued before the close. No frame announces it:
`AudioSubscription` reconnects and subscribes again, as after a server restart, each
failed attempt doubling the wait before the next, up to its start timeout. A `subscribe`
answered with `error` there is a failed attempt.

## Server to client: the utterances

```json
{"type":"subscribed","device":"Headset","subscribers":2}
{"type":"speech_start"}                    // onset — a UI's "..." indicator; no audio follows
{"type":"segment","samples":90112}         // header; the NEXT binary frame is the audio
<binary frame>                             // int16 mono PCM LE
{"type":"partial","samples":24576}         // answer to so_far; the NEXT binary frame is the audio
<binary frame>                             // int16 mono PCM LE, empty when samples is 0
{"type":"devices","devices":[{"name":"Headset","is_default":false}],"current":null}
{"type":"device","device":"Headset"}
{"type":"unsubscribed"}
{"type":"error","message":"cannot open the microphone: ..."}
```

**What crosses this socket is an utterance, not a frame stream.** The real-time path,
the cpal callback, the ring and the 32 ms VAD loop, stays inside `mic_server`, which is
why a WebSocket is fast enough here. The first segment of an utterance carries its
pre-roll, the ~800 ms before onset, so the first word is not cut; a piece after a
`MAX_SEGMENT_SAMPLES` cut carries none.

**A segment carries at most `audio_core::protocol::MAX_SEGMENT_SAMPLES`**, one 16 MiB frame,
the largest a tokio-tungstenite subscriber reads and `stt_server` takes. An utterance with no
silence long enough to end it arrives as consecutive segments, cut at a VAD frame boundary.

**`so_far` is answered with `partial`, to the asker alone.** It carries the utterance the
server is recording, from its onset with its pre-roll, as it stands when the VAD loop
reads the request, at most one VAD frame later; `samples` is 0, with an empty binary frame,
when nothing is being recorded. It arrives after every segment the server sent the asker
before it, so a segment that ended the utterance first is already read, and the `partial`
then holds the next utterance or nothing. A session that is not subscribed is answered
`error`. A server that predates `so_far` ignores it as an unknown `type` and answers
nothing, so a client bounds its wait for the `partial`.

## A refusal on the audio socket

```
the mic server speaks protocol 2 and this client speaks 1 — the two were built from
different checkouts
```

`AudioSubscription` returns that instead of holding a socket it half understands and
reporting a quiet room. A greeting it cannot read is refused the same way, as
`the mic server's greeting could not be read: ...`, naming what came instead of a `ready`,
on `subscribe` and on the device queries. On a reconnect the two part: an unreadable
greeting is a failed attempt, tried again after the doubled wait, since a server
mid-restart can close before it greets, and a version mismatch ends the subscription. A
`ready` whose `channels` and `sample_width` are not mono int16 is not refused: it is logged
as a warning, and the segments are decoded as mono int16.

---

# The worker pipe

One JSON object per line. The host writes requests on the worker's stdin and reads answers
on its stdout, which carries nothing else ([rule 6](#the-rules)).

## The handshake

The first line a worker writes, before it imports anything heavy:

```json
{"type":"hello","protocol":1,"worker":"stt"}
```

`hello()` in `worker_proto.py` writes it. `PythonWorker::hello` reads it under the worker's
own read timeout and refuses it three ways, each naming what it saw:

```
worker exited before its hello line: <script>
first line from <script> is not a hello: <the first 200 characters>
<script> speaks worker protocol 2, this host speaks 1
```

The line comes before the model load, so a host knows it is talking to a worker of a
version it understands before it spends the seconds or minutes the model costs. Without it,
the first sign of a broken environment would be a request answered wrongly or not at all.

`worker` names the job, for the host's log; the host checks `protocol`.
`ManagedWorker::start` reads the line on every spawn and respawn, and a worker refused
there is killed and leaves the slot empty.

`worker_core::PROTOCOL` and `worker_proto.PROTOCOL` are the same number in two languages,
held together by `worker::tests::protocol_matches_the_python_half`, which reads the Python
constant out of its file. The mock workers state it again, and
`the_mocks_announce_the_protocol_this_host_accepts` (worker_core) and
`the_mock_worker_announces_the_protocol_this_host_accepts` (stt_core) hold them to it. Bump
it when a host of the previous version can no longer read what a worker of this one
writes. A new request type, or a new field on an existing line, does not need a bump.

## Requests and replies

```json
-> {"type":"stt_warmup"}
<- {"type":"done","ok":true}
<- {"type":"done","ok":false,"error":"..."}

-> {"type":"transcribe","audio":"<base64 float32 LE>","sample_rate":16000}
<- {"type":"done","ok":true,"text":"what was said"}
<- {"type":"done","ok":false,"error":"STT not available","text":""}
```

Those two verbs are all the STT worker answers. `WorkerRequest` and `WorkerReply` in
`stt/rust/src/pipeline.rs` are that protocol as types, so a host cannot send another verb.

Audio on this wire is base64 mono float32 little-endian at `sample_rate`; the worker
resamples to Whisper's 16 kHz itself. The PCM crosses the socket as int16, and
`samples_to_f32_b64` in `stt/rust/src/pipeline.rs` is the one place it becomes float
(`/ 32768.0`, matching `np.int16 / 32768.0` on the Python side of every audio path in this
tree).

**Every answer ends with one verdict.** Its last line is a `done` carrying `ok`, and a
failure carries the reason. `worker_proto` has two functions for it, `write_ok` and
`write_failed`, so a failure cannot be reported without a reason. The handshake is what
makes requiring a verdict safe: a worker of an older generation is refused at spawn instead
of misread at its first request. `write_done` is the line `write_ok` and `write_failed`
write through, and a `done` it writes with no `ok` is read as a failure, as
`run_main_loop`'s own refusals are. [docs/history.md](history.md#one-hello-one-verdict) has
the two conventions this replaced.

A worker may write `{"type":"error","message":"..."}` before its verdict, as
`run_main_loop` does for a request it could not dispatch; it is kept as the reason for a
verdict that carries none.

## The rules

1. **Requests are answered one at a time, in order**, each ending with its own `done` line.
   The host reads by that rule.
2. **An empty `text` with `ok: true` is silence, not a failure**, at every level: the STT
   socket's empty `text` frame is made of it. The `error` field tells "nothing to
   transcribe with" apart from "nobody was talking": a worker whose transcriber was never
   built answers `ok: false` with "STT not available". A crashed worker is respawned and
   retried, and the fresh process loads its model inside the retried request.
3. **A failed request empties the worker slot**, so the next one re-runs bring-up
   (spawning a worker, reading its `hello` and warming its model): a worker that timed out
   still has a `done` line coming, and the next request would read it as its own.
4. **Reads are bounded.** A worker that stops answering produces a timeout, and the
   caller chooses the bound per request: `worker_core::DEFAULT_WORKER_READ_TIMEOUT` unless
   it names one, `WARMUP_READ_TIMEOUT` for the STT warmup
   ([docs/history.md](history.md#a-first-model-download-is-read-under-its-own-bound-2026-11-07)).
5. **stdin is polled, never blocked on.** `worker_proto._stdin_lines` asks the pipe how many
   bytes are waiting (`PeekNamedPipe` on Windows, `select` and `FIONREAD` elsewhere), reads
   that many, and sleeps 20 ms when there are none.
   [docs/history.md](history.md#the-stdin-reader-must-poll-never-block-2026-09-01) has the
   deadlock a blocking read caused, and
   [the 2026-11-11 section](history.md#the-stdin-reader-takes-what-is-waiting-not-one-byte-2026-11-11)
   the cost of reading one byte per poll.
6. **stdout carries the protocol and nothing else.** `worker_proto` rebinds `sys.stdout` to
   stderr at import, so a model loader's progress bar cannot corrupt the wire. A test that
   reads a worker's stdout reads that rebind, so a guardrail must not report through a
   channel its subject controls;
   [docs/history.md](history.md#the-guardrail-that-could-not-fail-2026-08-27) has the test
   that passed on an empty stdout for months.

## Another worker on this layer

`worker_core` has no domain in it, and `worker_core/python/worker_proto.py` is a
distribution of its own, so a worker that is not speech-to-text does not import a
speech-to-text package to get its protocol. Writing one is `hello("yourname")`, then
`run_main_loop({...})` with a handler per verb, each answering through `write_ok` or
`write_failed`. [worker_core/README.md](../worker_core/README.md) has the request loop and
the read bounds. `stt/python/worker_stt.py` is the worker built that way; the three mock
workers in the test suites write the protocol by hand, with the standard library alone.
