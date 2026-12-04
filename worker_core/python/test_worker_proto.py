"""Tests for `worker_proto`: the writers and the request loop every worker runs.

Each test runs a real subprocess and reads its real stdout, because `worker_proto`
rebinds `sys.stdout` at import and a captured one would read nothing (the guardrail rule
beside the rebind in worker_proto.py).

Run: python -m pytest worker_core/python/test_worker_proto.py -q
"""

import json
import subprocess
import sys
import textwrap
import time
from pathlib import Path

import pytest

HERE = Path(__file__).resolve().parent

# Long enough that a request written during a `slow` one arrives while its handler runs.
SLOW_S = 0.6

# A worker with three verbs: `slow` sleeps SLOW_S and answers with how long it took;
# `echo` answers at once, for the ordering tests; `boom` raises before it answers.
WORKER = textwrap.dedent(
    """
    import sys, time
    sys.path.insert(0, %r)
    from worker_proto import write_json, run_main_loop

    async def slow(req):
        t0 = time.perf_counter()
        time.sleep(%r)
        write_json({"type": "done", "waited_ms": (time.perf_counter() - t0) * 1000})

    async def echo(req):
        write_json({"type": "done", "n": req.get("n")})

    async def boom(req):
        raise RuntimeError("the handler broke")

    run_main_loop({"slow": slow, "echo": echo, "boom": boom})
    """
) % (str(HERE), SLOW_S)


def _lines_of(tmp_path, body):
    """Run `body` in a child that imported `worker_proto`; its real stdout, as JSON lines."""
    script = tmp_path / "writer.py"
    script.write_text(
        "import sys\nsys.path.insert(0, %r)\n" % (str(HERE),) + textwrap.dedent(body),
        encoding="utf-8",
    )
    proc = subprocess.run(
        [sys.executable, "-u", str(script)],
        stdin=subprocess.DEVNULL, capture_output=True, text=True, encoding="utf-8",
        timeout=30,
    )
    assert proc.returncode == 0, proc.stderr
    return proc.stdout.splitlines()


# Announces itself, lets a library print, then answers: the order on stdout is the
# contract. A script of its own, because the first bytes the process writes are under test.
HELLO_WORKER = textwrap.dedent(
    """
    import sys
    sys.path.insert(0, %r)
    from worker_proto import PROTOCOL, hello, write_done
    hello("under_test")
    print("a library's progress bar")
    write_done({"after": "hello", "protocol": PROTOCOL})
    """
) % (str(HERE),)


def test_the_reader_is_told_every_byte_waiting_on_the_pipe(tmp_path):
    """`_bytes_waiting` answers the count, so `_stdin_lines` reads a request at once and
    not a byte per poll (docs/history.md, section The stdin reader takes what is waiting,
    not one byte (2026-11-11)). 4000 bytes fits any platform's pipe buffer."""
    lines = _lines_of(
        tmp_path,
        """
        import os
        from worker_proto import _bytes_waiting, write_json
        r, w = os.pipe()
        os.write(w, b"x" * 4000)
        write_json({"waiting": _bytes_waiting(r)})
        """,
    )
    assert [json.loads(line) for line in lines] == [{"waiting": 4000}]


def test_hello_is_the_first_line_on_the_real_stdout(tmp_path):
    """The handshake, on the child's real stdout, which is where the host, the Rust side of
    the pipe, reads it.

    Fails if the hello is missing or not first, and, since the line count is exact, if
    `print` reaches the protocol channel.
    """
    script = tmp_path / "hello_worker.py"
    script.write_text(HELLO_WORKER, encoding="utf-8")
    proc = subprocess.run(
        [sys.executable, "-u", str(script)],
        stdin=subprocess.DEVNULL, capture_output=True, text=True, encoding="utf-8",
        timeout=30,
    )
    assert proc.returncode == 0, proc.stderr

    lines = [json.loads(line) for line in proc.stdout.splitlines() if line.strip()]
    assert lines[0] == {"type": "hello", "protocol": 1, "worker": "under_test"}, proc.stdout
    assert len(lines) == 2, f"only the protocol may reach stdout: {proc.stdout!r}"
    assert lines[1] == {"type": "done", "after": "hello", "protocol": 1}
    assert "a library's progress bar" in proc.stderr


def test_a_failed_request_says_why_and_a_successful_one_does_not(tmp_path):
    """The verdict convention, as bytes: the verdict is the `done` line that ends every
    answer; `write_failed` always carries a reason, `write_ok` never does, and a reason
    that is an exception is written as its text."""
    lines = _lines_of(
        tmp_path,
        """
        from worker_proto import write_ok, write_failed
        write_ok()
        write_ok({"text": "what was said"})
        write_failed("STT not available", {"text": ""})
        write_failed(ValueError("no model"))
        """,
    )
    assert [json.loads(line) for line in lines] == [
        {"type": "done", "ok": True},
        {"type": "done", "ok": True, "text": "what was said"},
        {"type": "done", "ok": False, "error": "STT not available", "text": ""},
        {"type": "done", "ok": False, "error": "no model"},
    ], lines


def test_an_error_and_a_done_are_exactly_their_lines(tmp_path):
    """`write_error` and `write_done`, as bytes: one line each, the error's message as
    text whatever it was given, and a `done` that carries what it was handed and nothing
    when handed nothing."""
    lines = _lines_of(
        tmp_path,
        """
        from worker_proto import write_error, write_done
        write_error("model not loaded")
        write_error(RuntimeError("the device is gone"))
        write_done()
        write_done({})
        write_done({"n": 1})
        """,
    )
    assert [json.loads(line) for line in lines] == [
        {"type": "error", "message": "model not loaded"},
        {"type": "error", "message": "the device is gone"},
        {"type": "done"},
        {"type": "done"},
        {"type": "done", "n": 1},
    ], lines


def test_a_lone_surrogate_never_reaches_the_pipe(tmp_path):
    """`_sanitize`, through `write_json`, which every writer goes through.

    A lone surrogate is what a decoder with `errors="surrogateescape"` leaves in a string
    it could not read, and `json.dumps` writes it as a `\\ud800` escape that serde_json
    refuses, so the host would see a protocol fault for a transcript. It is replaced in a
    value, a list or a nested object, and what is not a string passes through.
    """
    lines = _lines_of(
        tmp_path,
        """
        from worker_proto import write_json
        write_json({"type": "done", "text": "a\\ud800b", "items": ["\\udcff", 3],
                    "nested": {"k": "\\ud83d"}, "n": 7, "ok": True})
        """,
    )
    assert len(lines) == 1, lines
    assert "\\ud" not in lines[0], f"a surrogate escape reached the pipe: {lines[0]}"
    assert json.loads(lines[0]) == {
        "type": "done", "text": "a?b", "items": ["?", 3], "nested": {"k": "?"}, "n": 7,
        "ok": True,
    }


@pytest.fixture
def worker(tmp_path):
    script = tmp_path / "worker.py"
    script.write_text(WORKER, encoding="utf-8")
    proc = subprocess.Popen(
        [sys.executable, "-u", str(script)],
        stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
        text=True, encoding="utf-8",
    )
    try:
        yield proc
    finally:
        if proc.poll() is None:
            proc.kill()
        proc.wait(timeout=10)


def _send(proc, obj):
    proc.stdin.write(json.dumps(obj) + "\n")
    proc.stdin.flush()


def _read(proc):
    line = proc.stdout.readline()
    assert line, "the worker closed stdout"
    return json.loads(line)


def _up(proc):
    """Wait until the loop is actually serving, so a later sleep means what it says."""
    _send(proc, {"type": "echo", "n": "up"})
    assert _read(proc)["n"] == "up"


def test_requests_are_answered_in_order(worker):
    for n in range(3):
        _send(worker, {"type": "echo", "n": n})
    assert [_read(worker)["n"] for _ in range(3)] == [0, 1, 2]


def test_a_slow_handler_holds_the_queue(worker):
    # A request written while a handler runs waits its turn: its answer comes after the
    # running handler's `done`, never between that handler's lines.
    _up(worker)
    _send(worker, {"type": "slow"})
    time.sleep(SLOW_S / 3)
    _send(worker, {"type": "echo", "n": 7})
    first = _read(worker)
    assert "waited_ms" in first, f"the queued echo overtook the slow handler: {first}"
    assert _read(worker) == {"type": "done", "n": 7}


def test_a_request_the_loop_cannot_serve_is_still_answered_with_its_done(worker):
    # The host reads until `done`, so each of these three ends in one: a line
    # `parse_request` cannot read (with where it stopped), a type with no handler, and a
    # handler that raised. The loop serves the next request after all three.
    _up(worker)
    worker.stdin.write("{not json\n")
    worker.stdin.flush()
    refused = _read(worker)
    assert refused["type"] == "error", refused
    assert refused["message"].startswith("Invalid JSON: "), refused
    assert "line 1 column 2" in refused["message"], refused
    assert _read(worker) == {"type": "done"}

    _send(worker, {"type": "nope"})
    assert _read(worker) == {"type": "error", "message": "Unknown type: nope"}
    assert _read(worker) == {"type": "done"}

    _send(worker, {"type": "boom"})
    assert _read(worker) == {"type": "error", "message": "Internal error in boom: the handler broke"}
    assert _read(worker) == {"type": "done"}

    _send(worker, {"type": "echo", "n": "after"})
    assert _read(worker) == {"type": "done", "n": "after"}


def test_eof_ends_the_loop(worker):
    _up(worker)
    worker.stdin.close()
    assert worker.wait(timeout=10) == 0
