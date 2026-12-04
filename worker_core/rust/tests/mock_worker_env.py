"""Mock worker that answers with the environment it was started in.

It imports only the standard library, so it runs with no PYTHONPATH, which is what
`tests/spawn_env.rs` checks.

`{"type": "slow", "ms": N}` answers N milliseconds late (`tests/read_bounds.rs`,
`tests/cancel.rs`). `{"type": "garbage", "chars": N}` answers with N characters that are
not JSON (`tests/crash_recovery.rs`).

`MOCK_HELLO` sets the first line (`tests/handshake.rs`): `1`, the default, is a correct
hello, `off` writes another line, `exit` dies without writing, and any other number
declares that number. The hello is written by hand, and its default is held to
`worker_core::PROTOCOL` by `worker::tests::the_mocks_announce_the_protocol_this_host_accepts`,
which says why.
"""

import json
import os
import sys
import time

HELLO = os.environ.get("MOCK_HELLO", "1").strip()


def announce():
    if HELLO == "exit":
        sys.exit(3)
    if HELLO == "off":
        print(json.dumps({"type": "ready"}), flush=True)
        return
    print(json.dumps({"type": "hello", "protocol": int(HELLO), "worker": "env"}), flush=True)


def main():
    announce()
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        req = json.loads(line)
        if req.get("type") == "env":
            print(json.dumps({
                "type": "done",
                "pythonpath": os.environ.get("PYTHONPATH", "<unset>"),
                "ioencoding": os.environ.get("PYTHONIOENCODING", "<unset>"),
                "custom": os.environ.get("WORKER_CORE_TEST", "<unset>"),
            }), flush=True)
        elif req.get("type") == "slow":
            time.sleep(int(req.get("ms", 0)) / 1000.0)
            print(json.dumps({"type": "done", "slept_ms": req.get("ms", 0)}), flush=True)
        elif req.get("type") == "garbage":
            print("Loading " + "." * (int(req.get("chars", 0)) - len("Loading ")), flush=True)
        else:
            print(json.dumps({"type": "done"}), flush=True)


if __name__ == "__main__":
    main()
