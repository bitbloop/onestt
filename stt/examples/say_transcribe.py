"""Minimal stt_server client: send a WAV's audio over the socket, print what it heard.

    .venv/bin/python stt/examples/say_transcribe.py speech.wav
    .venv/bin/python stt/examples/say_transcribe.py --url ws://127.0.0.1:8771/ws speech.wav

From the checkout's root, in README.md's Quick start venv with `websockets` installed.
The STT socket written out for someone implementing a client; docs/protocol.md, section
The STT socket, is its text: every frame, the version rule and what a refusal says.
"""

import argparse
import asyncio
import json
import sys
import time
import wave

import websockets

# The socket protocol version this client speaks, `stt_core::protocol::PROTOCOL`.
# `worker_proto`'s is a separate number, for the worker pipe.
PROTOCOL = 1


def read_wav(path):
    """Read a WAV as int16 mono little-endian bytes, plus its sample rate."""
    with wave.open(str(path), "rb") as w:
        channels, width, rate, frames = w.getnchannels(), w.getsampwidth(), w.getframerate(), w.getnframes()
        raw = w.readframes(frames)
    if width != 2:
        raise SystemExit(f"{path}: expected 16-bit PCM, got {width * 8}-bit")
    if channels > 1:
        # The protocol carries mono; interleaved channels would be misread as one.
        import array
        samples = array.array("h", raw)
        mono = array.array("h", [
            sum(samples[i:i + channels]) // channels
            for i in range(0, len(samples), channels)
        ])
        raw = mono.tobytes()
    return raw, rate


async def transcribe(url, wav_path, state_rate):
    pcm, rate = read_wav(wav_path)
    samples = len(pcm) // 2
    print(f"wav    : {wav_path} ({samples / rate:.2f}s @ {rate}Hz, {len(pcm)}B)")

    async with websockets.connect(url, max_size=None, open_timeout=30) as ws:
        ready = json.loads(await ws.recv())
        if ready.get("type") != "ready":
            print(f"!! expected ready, got {ready}", file=sys.stderr)
            return None
        # 0 is a server from before the field, and is accepted.
        spoken = ready.get("protocol", 0)
        if spoken not in (0, PROTOCOL):
            print(f"!! the server speaks protocol {spoken} and this client speaks "
                  f"{PROTOCOL}", file=sys.stderr)
            return None
        print(f"ready  : {ready['sample_rate']}Hz, language {ready['language']!r}, "
              f"protocol {spoken}")

        header = {"type": "transcribe"}
        if state_rate:
            header["sample_rate"] = rate
        t0 = time.perf_counter()
        await ws.send(json.dumps(header))
        await ws.send(pcm)

        while True:
            msg = await ws.recv()
            if isinstance(msg, (bytes, bytearray)):
                continue                       # the server sends no audio
            data = json.loads(msg)
            if data.get("type") == "text":
                print(f"time   : {(time.perf_counter() - t0) * 1000:.0f}ms")
                print(f"text   : {data['text']!r}")
                await ws.send(json.dumps({"type": "stop"}))
                return data["text"]
            if data.get("type") == "error":
                print(f"!! error: {data.get('message')}", file=sys.stderr)
                return None


def main():
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("wav", help="16-bit PCM WAV file to transcribe")
    ap.add_argument("--url", default="ws://127.0.0.1:8771/ws")
    ap.add_argument("--no-rate", action="store_true",
                    help="omit sample_rate from the header (use the declared rate)")
    args = ap.parse_args()

    text = asyncio.run(transcribe(args.url, args.wav, not args.no_rate))
    if text is None:
        return 1
    return 0 if text.strip() else 2      # empty text is valid, but not a useful demo


if __name__ == "__main__":
    sys.exit(main())
