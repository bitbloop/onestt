"""Mock STT worker: the JSON-line protocol with no model behind it.

Serves `transcribe` and `stt_warmup`, the requests worker_stt.py serves, and answers
anything else with an error. `transcribe` answers with the sample count and rate it
received, so a test checks the whole conversion from int16 wire bytes to base64 f32. At
start it writes the model and the two bounds the host (the Rust process that spawned it)
gave it to stderr, so a test reads in the server's log what reached the worker.

The hello is written by hand because this mock imports only the standard library; the
number is held to `worker_core::PROTOCOL` by
`pipeline::tests::the_mock_worker_announces_the_protocol_this_host_accepts`.

  MOCK_STT_EMPTY=1        every transcript is "", which is an answer, not an error
  MOCK_STT_FAIL_WARMUP=1  warmup fails, as a model that cannot load does
  MOCK_STT_NO_MODEL=1     warmup works but `transcribe` has no model, as a worker whose
                          transcriber was never built answers: a failed verdict (the
                          `done` line that ends an answer, its `ok` false) rather
                          than ""
  MOCK_STT_HOLD_S=<s>     `transcribe` answers that many seconds late, as a long
                          utterance holds the worker
"""

import base64
import json
import os
import sys
import time

EMPTY = os.environ.get("MOCK_STT_EMPTY") == "1"
FAIL_WARMUP = os.environ.get("MOCK_STT_FAIL_WARMUP") == "1"
NO_MODEL = os.environ.get("MOCK_STT_NO_MODEL") == "1"
HOLD_S = float(os.environ.get("MOCK_STT_HOLD_S", "0"))


def say(obj):
    print(json.dumps(obj), flush=True)


def handle(request):
    req_type = request.get("type", "")

    if req_type == "transcribe":
        if NO_MODEL:
            # Exactly what worker_stt.py answers with no transcriber built.
            say({"type": "done", "ok": False, "error": "STT not available", "text": ""})
            return
        samples = len(base64.b64decode(request.get("audio", ""))) // 4
        rate = request.get("sample_rate", 0)
        time.sleep(HOLD_S)
        say({"type": "done", "ok": True,
             "text": "" if EMPTY else f"heard {samples} samples at {rate}Hz"})
        return

    if req_type == "stt_warmup":
        if FAIL_WARMUP:
            say({"type": "done", "ok": False, "error": "mock: no model"})
        else:
            say({"type": "done", "ok": True})
        return

    say({"type": "error", "message": f"Unknown type: {req_type}"})
    say({"type": "done", "ok": False, "error": f"Unknown type: {req_type}"})


if __name__ == "__main__":
    print("mock worker: " + " ".join(
        f"{name}={os.environ.get(name)}"
        for name in ("STT_MODEL", "STT_LONGEST_REQUEST_S", "STT_ANSWER_WITHIN_S")
    ), file=sys.stderr, flush=True)
    say({"type": "hello", "protocol": 1, "worker": "stt"})
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        try:
            handle(json.loads(line))
        except Exception as e:
            say({"type": "error", "message": str(e)})
            say({"type": "done"})
