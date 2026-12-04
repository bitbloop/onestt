"""Minimal stt worker client: spawn the worker, transcribe a WAV, print the text.

    .venv/bin/python stt/examples/transcribe_file.py speech.wav
    .venv/bin/python stt/examples/transcribe_file.py --model medium.en --compute-type int8 speech.wav
    .venv/bin/python stt/examples/transcribe_file.py --model auto --answer-within 30 speech.wav

From the checkout's root, in README.md's Quick start venv, which holds the worker's
packages and is the worker's interpreter unless `--python` names another. It drives
`stt/python/worker_stt.py` as the Rust host does, with no server; docs/protocol.md,
section The worker pipe, is that protocol. There is no `--device`:
docs/history.md, section STT on the CPU: 4-12x, measured 2026-08-02.

The worker has no defaults, so this script sets all three `STT_*` values, and under
`auto` the two bounds the worker picks its model against: the WAV's own length, the one
request this script sends, and `--answer-within`. Its stderr is inherited, so the model
load is visible.
"""

import argparse
import base64
import json
import os
import subprocess
import sys
import time
import wave
from pathlib import Path

import numpy as np

# The worker protocol version this client accepts. It is a host, so it does not import
# `worker_proto`, which would rebind its stdout to stderr.
PROTOCOL = 1

# The model name under which the worker picks its own model, `stt_worker.transcriber.AUTO`,
# which this host does not import either.
AUTO = "auto"

MODULE = Path(__file__).resolve().parents[1]          # stt/
REPO = MODULE.parent
WORKER = MODULE / "python" / "worker_stt.py"
PYTHONPATH = [MODULE / "python", REPO / "worker_core" / "python"]


def read_wav(path):
    """Read a WAV into mono float32 in [-1, 1], plus its sample rate."""
    with wave.open(str(path), "rb") as w:
        channels, width, rate, frames = w.getnchannels(), w.getsampwidth(), w.getframerate(), w.getnframes()
        raw = w.readframes(frames)
    if width != 2:
        raise SystemExit(f"{path}: expected 16-bit PCM, got {width * 8}-bit")
    audio = np.frombuffer(raw, dtype=np.int16).astype(np.float32) / 32768.0
    if channels > 1:
        audio = audio.reshape(-1, channels).mean(axis=1)
    return audio, rate


def greeting(proc):
    """Read the worker's `hello` — the first line it writes, before it loads anything."""
    line = proc.stdout.readline()
    if not line:
        raise SystemExit("worker exited before its hello line — see its stderr above")
    said = json.loads(line)
    if said.get("type") != "hello":
        raise SystemExit(f"first line from the worker is not a hello: {line.strip()}")
    if said.get("protocol") != PROTOCOL:
        raise SystemExit(
            f"the worker speaks protocol {said.get('protocol')} and this client speaks {PROTOCOL}"
        )
    return said


def worker_env(args, seconds):
    """The worker's whole environment: under `auto`, the two bounds it picks its model
    against, the longest request being this WAV's `seconds`, the one request sent."""
    env = dict(os.environ)
    env["PYTHONPATH"] = os.pathsep.join(str(p) for p in PYTHONPATH)
    env["PYTHONIOENCODING"] = "utf-8"
    # As `host::worker_envs` does: nothing the worker loads can reach a GPU.
    env["CUDA_VISIBLE_DEVICES"] = ""
    env["STT_MODEL"] = args.model
    env["STT_COMPUTE_TYPE"] = args.compute_type
    env["STT_LANGUAGE"] = args.language
    if args.model == AUTO:
        env["STT_LONGEST_REQUEST_S"] = str(seconds)
        env["STT_ANSWER_WITHIN_S"] = str(args.answer_within)
    return env


def request(proc, message):
    """Send one JSON line, read until the worker's `done`. Returns that message."""
    proc.stdin.write(json.dumps(message) + "\n")
    proc.stdin.flush()
    while True:
        line = proc.stdout.readline()
        if not line:
            raise SystemExit("worker exited without answering — see its stderr above")
        reply = json.loads(line)
        if reply.get("type") == "done":
            return reply
        if reply.get("type") == "error":
            print(f"!! {reply.get('message')}", file=sys.stderr)


def main():
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("wav", help="16-bit PCM WAV file to transcribe")
    ap.add_argument("--python", default=sys.executable, help="interpreter for the worker")
    ap.add_argument("--model", default="medium.en", help=f"whisper model size, or {AUTO}")
    ap.add_argument("--compute-type", default="int8", help="a cpu quantization; int8 ships")
    ap.add_argument("--language", default="en", help="language code")
    ap.add_argument("--answer-within", type=float, metavar="SECONDS",
                    help="under --model auto, the seconds the answer is to come within")
    args = ap.parse_args()
    if args.model == AUTO and args.answer_within is None:
        ap.error(f"--model {AUTO} needs --answer-within: {AUTO} picks the most accurate "
                 "model that answers the longest request, this WAV, within that many seconds")

    audio, rate = read_wav(args.wav)
    print(f"wav    : {args.wav} ({len(audio) / rate:.2f}s @ {rate}Hz)")
    print(f"worker : {WORKER}")

    proc = subprocess.Popen(
        [args.python, "-u", str(WORKER)],
        stdin=subprocess.PIPE, stdout=subprocess.PIPE, env=worker_env(args, len(audio) / rate),
        text=True, encoding="utf-8", errors="replace",
    )
    try:
        said = greeting(proc)
        print(f"hello  : worker {said.get('worker')!r}, protocol {said.get('protocol')}")

        t0 = time.perf_counter()
        warm = request(proc, {"type": "stt_warmup"})
        print(f"warmup : {warm} in {(time.perf_counter() - t0) * 1000:.0f}ms")
        if not warm.get("ok"):
            return 1

        t0 = time.perf_counter()
        done = request(proc, {
            "type": "transcribe",
            "audio": base64.b64encode(audio.astype(np.float32).tobytes()).decode(),
            "sample_rate": rate,
        })
        elapsed = time.perf_counter() - t0
        text = done.get("text", "")
        print(f"time   : {elapsed * 1000:.0f}ms")
        print(f"text   : {text!r}")
        return 0 if text else 2      # empty text is valid, but not a useful demo
    finally:
        proc.stdin.close()
        proc.wait(timeout=30)


if __name__ == "__main__":
    sys.exit(main())
