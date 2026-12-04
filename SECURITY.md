# Security policy

## Reporting

Use GitHub's private vulnerability reporting on this repository: the **Security** tab,
"Report a vulnerability". It opens a draft advisory only the maintainer can read.

No email address is published: an address in a public file reaches scrapers first, and the
advisory route is private and tracked.

There is no bounty and no response-time promise. This is one person's project; expect an
acknowledgement, not a schedule.

## Supported versions

| version | supported |
|---|---|
| the tip of the default branch | yes |
| anything else | no |

`1.0.0` is not released yet. Once there are tags, this table names the ones that still get
fixes.

## What this software is, for the purpose of judging a report

Two **local singletons**, one process each per machine, and two clients of them:

* **`mic_server`** binds a loopback port and is the only process in this tree that opens
  the microphone. It broadcasts speech segments, each an utterance or a piece of a long
  one, to whoever subscribes.
* **`stt_server`** binds a loopback port, turns PCM into text, and spawns one Python
  subprocess to do it over stdin/stdout.
* **`stt_mcp`** is a client of both, over the Model Context Protocol on stdio.
* **`onestt`** is the same client as a command line. It binds nothing, and it holds a
  connection only for the length of one verb.

[README.md](README.md) describes the four processes and their ports, and
[docs/protocol.md](docs/protocol.md) every frame (one WebSocket message) they exchange.

Nothing here authenticates, and nothing here is meant to face a network. Three properties
follow from that, and they are **not** vulnerabilities:

* **The WebSockets have no authentication.** Any process on the machine, running as any
  user, that can open a loopback socket can subscribe to the microphone or send audio to be
  transcribed. The trust boundary is the machine: these are shared local resources for the
  agents on one box, like a sound daemon. It holds the other way too: a process of another
  account listening on a server's port before the server does receives the audio a client
  sends and chooses what comes back, since no client can tell it from the real server.
* **`host` is a setting**, the address a server binds. Configuring either server onto a
  non-loopback address publishes an unauthenticated microphone or transcriber to whatever
  network that address reaches. That is the operator's decision (the operator being the
  person who runs the servers on the machine), and the default is loopback.
* **The microphone is open while anyone subscribes to `mic_server`.** Recording is what
  it is for. Nothing here decides whose voice may be recorded; see
  [Model terms](THIRD_PARTY_NOTICES.md#model-terms).

## What holds

A report showing one of these broken is in scope:

* **No lookup reads the directory a process is started in.** A module's root, its worker
  script and its config file are found from the running executable's own path, or named by
  `STT_SERVER_CONFIG`, `MIC_SERVER_CONFIG` and `module_dir`; a `python/worker_stt.py` or
  `stt_server.toml` left in the working directory is never read. The working directory
  counts only for a relative path the operator writes into a setting.
* **No lookup takes a directory or file another account owns.** A module root, a config
  file or a server binary that a client starts is taken from disk only when its owner is
  the running account or the system: on Unix root, with no group or other write bit set,
  and on Windows LocalSystem or the Administrators group. So a binary run outside a
  checkout from under `/tmp` takes no `/tmp/stt` or `/tmp/audio` another account left
  there.
  [server_core/README.md](server_core/README.md#finding-a-module-from-a-working-directory-that-is-nothing-to-do-with-it)
  states the rule.
* **A browser page cannot use either socket.** A browser sends `Origin` on every WebSocket
  handshake and no client here sends one, so both servers answer a handshake carrying it,
  whatever its value, with 403 and never upgrade it (docs/protocol.md,
  [The STT socket](docs/protocol.md#the-stt-socket) and
  [The audio socket](docs/protocol.md#the-audio-socket)).
* **One request to `stt_server` is bounded before a worker sees it.** A `sample_rate`
  outside the range [docs/protocol.md](docs/protocol.md#client-to-server-two-verbs) states
  is answered with an `error` frame and reaches no worker, and a message larger than one
  frame, `stt_core::protocol::MAX_PCM_BYTES`, ends the connection.
* **`transcribe_file` and `onestt transcribe` read only a regular file of at most that
  frame.** The file's metadata is asked before it is opened, so a FIFO, a device or a
  directory is refused unread; on Windows a network share or a device-namespace path is
  refused before the filesystem is asked anything.
* **The state directory is private to its account.** On Unix a client that starts a server
  makes the directory owner-only before it takes the start lock, and refuses one it cannot
  (another account's) or a symlink; on Windows the default is per-user already,
  `%LOCALAPPDATA%` or else the account's temp directory
  ([State on disk](README.md#state-on-disk)).

## In scope

* Anything that lets a party who is **not already on the machine** reach either server,
  run code, or read a file, including through a malformed WebSocket frame at the default
  loopback binding. A web page in a browser on the machine is such a party.
* Memory unsafety, a panic that takes a server down, or a hang reachable from a frame or a
  worker reply that a client controls. The PCM path in particular: a header frame states a
  sample rate and a binary frame follows it.
* The subprocess spawn path: the interpreter named by `python_exe`, the two roots put on
  the worker's `PYTHONPATH`, and the environment a worker inherits.
* Path handling for a client-supplied path: `transcribe_file{path}` on the MCP surface
  reads a file the caller names.
* Audio or a transcript reaching somewhere the caller did not ask for: a log, a temporary
  file, a broadcast to a subscriber that should not have had it, or the network.
  Transcription is local. The model load is not: for a model named by size or Hub id, as
  the shipped one is, each load asks huggingface.co for the model's current revision and
  fetches whatever of it is not cached, so the weights follow the upstream repository.
  `HF_HUB_OFFLINE=1` in `stt_server`'s environment, which its worker inherits, stops that
  request once the weights are cached.
* The per-account files: the start locks and the servers' logs under the state directory
  ([State on disk](README.md#state-on-disk)), which a second local user must not be able
  to reach.

## Out of scope

* The absence of authentication on the loopback sockets, and the ability of any local
  process to subscribe to the microphone. See above.
* Reaching a server that was configured onto a public interface.
* Anything that presupposes an attacker who already executes code as your user.
* Vulnerabilities in the model weights or in the third-party packages the worker pulls in;
  report those upstream. [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md) names each one
  and where it came from.
* Resource use: a caller can queue a long recording and hold the transcriber for its
  duration.
* Recording somebody without their consent. That is a legal and ethical question about
  what an operator does with a microphone, not a defect in the software that opens it.

## What a good report contains

The commit, the platform, the configuration that reproduces it (the interpreter in
particular), and the smallest input that shows the behaviour. A frame, a worker reply, a
WAV or a command line is usually enough. If it needs a real microphone to reproduce, say
so: CI has none.
