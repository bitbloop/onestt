"""The JSON-line protocol every Python worker speaks to its Rust host.

The wire is docs/protocol.md, section The worker pipe. This module belongs to no domain,
so a worker imports no domain's package to get it.
"""

import sys
import os
import json
import time

# stdout is the protocol: from here on `print`, in this process and anything it imports,
# goes to stderr. A guardrail must not report through a channel its subject controls
# (docs/history.md, section The guardrail that could not fail (2026-08-27)).
_json_out = sys.stdout
sys.stdout = sys.stderr

# `hello()` declares it; `protocol_matches_the_python_half` holds it to
# `worker_core::PROTOCOL`. When to bump: docs/protocol.md, section The handshake.
PROTOCOL = 1


def _sanitize(obj):
    """Replace lone surrogates, which serde_json refuses, in every string of `obj`."""
    if isinstance(obj, str):
        return obj.encode('utf-8', errors='replace').decode('utf-8')
    if isinstance(obj, dict):
        return {k: _sanitize(v) for k, v in obj.items()}
    if isinstance(obj, list):
        return [_sanitize(v) for v in obj]
    return obj


def write_json(obj):
    """Write JSON response to the real stdout (JSON protocol channel)."""
    _json_out.write(json.dumps(_sanitize(obj)) + '\n')
    _json_out.flush()


def hello(worker):
    """Write the `hello` line: the worker's first line, written before it imports a model.

    `worker` names the job ("stt") for the host's log. docs/protocol.md, section The
    handshake, has why it comes first and what the host refuses.
    """
    write_json({"type": "hello", "protocol": PROTOCOL, "worker": str(worker)})


def write_error(message):
    """An `error` line. The request still ends with its own `done`."""
    write_json({"type": "error", "message": str(message)})


def write_done(extra=None):
    """The `done` line that ends every request, with `extra`'s fields added."""
    msg = {"type": "done"}
    if extra:
        msg.update(extra)
    write_json(msg)


# ---------------------------------------------------------------------------
# The verdict convention
# ---------------------------------------------------------------------------
# A request's verdict is the `done` line that ends its answer; these two write it with
# `ok`. Two functions rather than an `ok` flag, so a failure cannot be written without a
# reason.


def write_ok(extra=None):
    """The `done` line of a request that worked, with whatever it produced."""
    msg = {"ok": True}
    if extra:
        msg.update(extra)
    write_done(msg)


def write_failed(error, extra=None):
    """The `done` line of a request that did not, and the text saying why."""
    msg = {"ok": False, "error": str(error)}
    if extra:
        msg.update(extra)
    write_done(msg)


def parse_request(line):
    """Parse a JSON request line. Returns (request_dict, error_string)."""
    try:
        return json.loads(line), None
    except json.JSONDecodeError as e:
        return None, str(e)


def _bytes_waiting(fd):
    """How many bytes are waiting on stdin; `None` once the writer has closed it.

    The count, not 1, since a request is one line, and the STT worker's `transcribe`
    carries up to 44,739,244 bytes of base64 audio on it. A stdin that cannot be peeked
    (a console, when the worker is run by hand) reports 1 and may block; the deadlock
    `_stdin_lines` avoids needs a pipe.
    """
    if sys.platform == "win32":
        import ctypes
        import msvcrt

        kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
        avail = ctypes.c_ulong(0)
        ok = kernel32.PeekNamedPipe(
            ctypes.c_void_p(msvcrt.get_osfhandle(fd)), None, 0, None, ctypes.byref(avail), None,
        )
        if ok:
            return avail.value
        # 109 ERROR_BROKEN_PIPE: the host closed its end. 1 ERROR_INVALID_FUNCTION:
        # not a pipe at all.
        err = ctypes.get_last_error()
        return None if err == 109 else 1
    import fcntl
    import select
    import struct
    import termios

    readable, _, _ = select.select([fd], [], [], 0.02)
    if not readable:
        return 0
    # Readable with nothing waiting is the writer gone: 1 lets the read see the EOF.
    try:
        waiting = struct.unpack("i", fcntl.ioctl(fd, termios.FIONREAD, b"\0\0\0\0"))[0]
    except OSError:
        return 1
    return max(waiting, 1)


def _stdin_lines():
    """Yield stdin's lines, reading what is waiting and never blocking in a read.

    docs/history.md, section The stdin reader must poll, never block (2026-09-01);
    docs/history.md, section The stdin reader takes what is waiting, not one byte (2026-11-11).
    """
    fd = sys.stdin.fileno()
    buf = b""
    while True:
        n = _bytes_waiting(fd)
        if n is None:
            break
        if n == 0:
            time.sleep(0.02)
            continue
        chunk = os.read(fd, n)
        if not chunk:
            break
        buf += chunk
        while b"\n" in buf:
            line, buf = buf.split(b"\n", 1)
            yield line.decode("utf-8", errors="replace").strip()
    tail = buf.decode("utf-8", errors="replace").strip()
    if tail:
        yield tail


def run_main_loop(handlers, cleanup_fn=None):
    """Serve requests from stdin until EOF, one at a time and in order (docs/protocol.md,
    section The rules).

    A handler that raises, an unknown type and a line that is not JSON are each answered
    with an `error` and a `done`. stdin is read on its own thread, and a line waits in the
    queue until the request before it is answered.

    Args:
        handlers: request type -> async handler. Each writes its own `done` line.
        cleanup_fn: optional callable, run once stdin reaches EOF.
    """
    import asyncio
    import collections
    import logging
    import threading

    logger = logging.getLogger(__name__)
    cond = threading.Condition()
    inbox: collections.deque = collections.deque()
    _EOF = object()

    def _read_stdin():
        for line in _stdin_lines():
            if not line:
                continue
            with cond:
                inbox.append(parse_request(line))
                cond.notify()
        with cond:
            inbox.append(_EOF)
            cond.notify()

    def _take():
        """The next request, or `_EOF`. Blocks."""
        with cond:
            while not inbox:
                cond.wait()
            return inbox.popleft()

    threading.Thread(target=_read_stdin, name="worker-stdin", daemon=True).start()

    async def _loop():
        loop = asyncio.get_running_loop()
        while True:
            item = await loop.run_in_executor(None, _take)
            if item is _EOF:
                break
            req, err = item
            if err:
                logger.error("Invalid JSON: %s", err)
                write_error(f"Invalid JSON: {err}")
                write_done()
                continue

            req_type = req.get("type", "")
            handler = handlers.get(req_type)
            if handler:
                try:
                    await handler(req)
                except Exception as e:
                    logger.error("Handler '%s' crashed: %s", req_type, e, exc_info=True)
                    write_error(f"Internal error in {req_type}: {e}")
                    write_done()
            else:
                logger.warning("Unknown request type: %s", req_type)
                write_error(f"Unknown type: {req_type}")
                write_done()

        # EOF: the host closed stdin.
        logger.info("stdin closed, shutting down")
        if cleanup_fn:
            try:
                cleanup_fn()
            except Exception as e:
                logger.error("Cleanup error: %s", e)

    asyncio.run(_loop())
