"""Minimal mic_server client: attach to the microphone, print what it hears.

    .venv/bin/python audio/examples/subscribe.py                # 20 seconds on the default device
    .venv/bin/python audio/examples/subscribe.py --seconds 60
    .venv/bin/python audio/examples/subscribe.py --list         # just enumerate devices, attach to nothing
    .venv/bin/python audio/examples/subscribe.py --device "Headset"
    .venv/bin/python audio/examples/subscribe.py --url ws://127.0.0.1:41772/ws

From the checkout's root, in README.md's Quick start venv with `websockets` installed.
The frames it sends and reads are docs/protocol.md, section "The audio socket". Two of
these at once receive the same segments, each an utterance or a piece of a long one, from
one open device.
"""

import argparse
import asyncio
import json
import time

import websockets

# The socket protocol version this client speaks, `audio_core::protocol::PROTOCOL`.
PROTOCOL = 1


async def run(url, seconds, device, list_only):
    async with websockets.connect(url, max_size=None) as ws:
        ready = json.loads(await ws.recv())
        if ready.get("type") != "ready":
            raise SystemExit(f"expected ready, got {ready}")
        # 0 is a server from before the field, and is accepted.
        spoken = ready.get("protocol", 0)
        if spoken not in (0, PROTOCOL):
            raise SystemExit(f"the mic server speaks protocol {spoken} and this client "
                             f"speaks {PROTOCOL}")
        rate = ready.get("sample_rate", 16000)
        # The pre-roll is the audio from before the VAD's onset, sent in front of each
        # utterance.
        print(
            "ready  : {}Hz, {}ch, {}-byte samples, {} samples/frame, pre-roll {}f, "
            "silence {}ms, min speech {}ms, floor {} samples".format(
                rate, ready.get("channels"), ready.get("sample_width"),
                ready.get("frame_samples"), ready.get("preroll_frames"),
                ready.get("vad_silence_ms"), ready.get("vad_min_speech_ms"),
                ready.get("min_audio_samples"),
            )
        )

        await ws.send(json.dumps({"type": "list_devices"}))
        devices = json.loads(await ws.recv())
        for d in devices.get("devices", []):
            marker = "*" if d["name"] == devices.get("current") else " "
            default = " (default)" if d.get("is_default") else ""
            print(f"  {marker} {d['name']}{default}")
        if list_only:
            # Nothing was subscribed, so nothing opened a device: enumerating
            # microphones must never turn one on.
            await ws.send(json.dumps({"type": "stop"}))
            return

        await ws.send(json.dumps({"type": "subscribe", "device": device}))
        print(f"-- listening for {seconds}s --")

        t0 = time.monotonic()
        pending = None
        starts = segments = 0
        while time.monotonic() - t0 < seconds:
            try:
                left = seconds - (time.monotonic() - t0)
                msg = await asyncio.wait_for(ws.recv(), timeout=max(left, 0.01))
            except asyncio.TimeoutError:
                break
            if isinstance(msg, bytes):
                # The header said how many samples to expect; the frame is int16 LE.
                n = len(msg) // 2
                segments += 1
                print(f"[{time.monotonic() - t0:6.1f}s] segment {n} samples "
                      f"({n / rate:.2f}s){'' if pending in (None, n) else f' [header said {pending}]'}")
                pending = None
                continue
            frame = json.loads(msg)
            kind = frame.get("type")
            if kind == "speech_start":
                starts += 1
                print(f"[{time.monotonic() - t0:6.1f}s] speech_start")
            elif kind == "segment":
                pending = frame.get("samples")
            elif kind == "subscribed":
                print(f"attached: device={frame.get('device')} "
                      f"subscribers={frame.get('subscribers')}")
            elif kind == "error":
                # A refused `subscribe`: nothing is attached, so the window would hear
                # nothing.
                raise SystemExit(f"error  : {frame.get('message')}")

        print(f"-- done: {starts} speech_start, {segments} segments --")
        # A dropped connection detaches too: the server releases the device when the last
        # subscriber goes, however it goes.
        await ws.send(json.dumps({"type": "unsubscribe"}))
        await ws.send(json.dumps({"type": "stop"}))


def main():
    ap = argparse.ArgumentParser(description=__doc__,
                                 formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--url", default="ws://127.0.0.1:41772/ws")
    ap.add_argument("--seconds", type=float, default=20.0)
    ap.add_argument("--device", default=None, help="input device name; omit for the default")
    ap.add_argument("--list", action="store_true", help="enumerate devices and exit")
    args = ap.parse_args()
    asyncio.run(run(args.url, args.seconds, args.device, args.list))


if __name__ == "__main__":
    main()
