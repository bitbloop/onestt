# worker_core — the Python-subprocess layer, with no domain in it

A worker is a Python process that announces itself, then reads `{"type": ...}` JSON lines
on stdin and answers on stdout, ending every answer with a `done` line. That contract is
the same whatever the process does, so it lives here and in no domain module. A peer crate
of `server_core`: that one is the layer under a singleton server, this one the layer under
a subprocess.

```
worker_core/
  python/
    worker_proto.py        the protocol, and the stdout rebind every worker depends on
    test_worker_proto.py   the writers and the request loop, driven as real subprocesses
    pyproject.toml         the same module as a distribution, `worker-proto`, stdlib only
  rust/                    crate worker_core
    Cargo.toml             no features: no caller wants part of a subprocess layer
    src/lib.rs             what the crate is, and the rule that keeps a domain out of it
    src/worker.rs          PythonWorker: spawn, the hello handshake, send, read, kill
    src/pool.rs            ManagedWorker: restart-on-crash, one retry per request
    src/error.rs           WorkerError, the error type both return
    tests/handshake.rs     what a worker has to say before it is used
    tests/read_bounds.rs   which timeout an answer is read under
    tests/cancel.rs        a read the caller abandons mid-answer
    tests/spawn_env.rs     what a spawned child inherits, and what it does not
    tests/crash_recovery.rs    respawn and one retry, and their limits
    tests/common/mod.rs    the mock paths those five share, and a started mock
    tests/mock_worker_env.py   a worker with nothing behind it
    tests/mock_worker_crash.py a worker that dies on cue
```

**Nothing here may depend on `stt_core`, `audio_core` or any client**, so that every domain
crate can reach a worker without depending on another domain crate.

## The handshake and the verdict

[docs/protocol.md](../docs/protocol.md#the-worker-pipe) is the wire this crate and
`worker_proto.py` are the two halves of: the `hello` and its refusals, when to bump
`PROTOCOL`, and the verdict every answer ends with, a `done` line carrying `ok` (a `done`
without it is read as a failure).

## The two properties that are easy to lose

**stdout is the protocol, not a log.** `worker_proto` points `sys.stdout` at stderr on
import, so every worker imports it before any library that could print.
[docs/protocol.md](../docs/protocol.md#the-worker-pipe) has the rule, and
[The guardrail that could not fail](../docs/history.md#the-guardrail-that-could-not-fail-2026-08-27)
what it means for a test that reads a child's stdout.

**This crate states no filesystem layout.** Which roots a worker needs importable is a fact
about the caller's tree, so the caller states the environment, `PYTHONPATH` included, and
`spawn` passes it through. A guess here would fail late: `std::env::join_paths` does not
check that a path exists, so a wrong root shows up only as the worker dying before its
`hello`.

## The request loop

`run_main_loop(handlers, cleanup_fn)` answers one request at a time, in order, each with
its `done` line, and a line written while a handler runs waits in a queue. The reader
thread polls the pipe and never blocks in a read:
[docs/protocol.md](../docs/protocol.md#the-rules) states the rule, and
[docs/history.md](../docs/history.md#the-stdin-reader-must-poll-never-block-2026-09-01)
the hang a blocking read caused.

## Read bounds

`DEFAULT_WORKER_READ_TIMEOUT` applies when a caller states no bound. A tighter bound can
wrap the call; a looser one cannot, since the inner timeout fires first, so the `*_within`
variants carry it to the read. `stt_core`'s warmup asks through
`ManagedWorker::request_within`:
[A first model download is read under its own bound](../docs/history.md#a-first-model-download-is-read-under-its-own-bound-2026-11-07).

`read_line_cancellable` is a read the caller can abandon: it returns `Cancelled` once the
caller's flag is raised. `ManagedWorker::active_worker` is the worker to read it from, the
running one and never a restart, since a fresh process never saw the request.
`tests/cancel.rs` covers both.

## Tests

The `onestt_worker_core` line and the `worker_core/python` half of the pytest line in
[CONTRIBUTING.md](../CONTRIBUTING.md#getting-a-checkout-to-green). No Python package, model
or network is needed: the mocks import only the standard library, and `read_bounds` stands
milliseconds in for the default bound.
