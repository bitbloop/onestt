"""STT worker: faster-whisper on the CPU, in a process of its own.

`stt_server` spawns it with worker_core/python and stt/python on PYTHONPATH (pytest gets
them from conftest.py) and speaks the worker pipe through `worker_proto`: docs/protocol.md,
section The worker pipe. It writes `hello`, then serves `transcribe` and `stt_warmup`.

The process creates no CUDA context, whether or not torch arrives through ctranslate2:
docs/history.md, section The guardrail that could not fail (2026-08-27). The three model
values have no defaults, so the caller is the one place that says what STT runs, and
under `auto` it states the two bounds the pick, the model `auto` keeps, holds to as well.
"""

import sys
import os
import base64
import logging

from worker_proto import hello, run_main_loop, write_failed, write_ok

import numpy as np

logging.basicConfig(
    level=logging.INFO,
    format="[worker_stt] %(message)s",
    stream=sys.stderr,
)
logger = logging.getLogger(__name__)

# What the spawner must set. There is no device: STT runs on the CPU.
STT_ENV = ("STT_MODEL", "STT_COMPUTE_TYPE", "STT_LANGUAGE")
# What it must also set when STT_MODEL is `auto`: the seconds of audio in the longest
# request, and the seconds it reads an answer within. A named model times nothing.
STT_AUTO_ENV = ("STT_LONGEST_REQUEST_S", "STT_ANSWER_WITHIN_S")


def _require_env():
    """Read the STT values, or raise naming the one that is missing: `STT_ENV`, and
    `STT_AUTO_ENV` when the model is the ladder's pick, the ladder being the candidate
    models `auto` tries in order."""
    from stt_worker.transcriber import AUTO

    names = STT_ENV + (STT_AUTO_ENV if os.environ.get("STT_MODEL") == AUTO else ())
    missing = [name for name in names if not os.environ.get(name)]
    if missing:
        raise KeyError(
            f"{', '.join(missing)} not set — the caller states what STT runs; "
            "this worker has no defaults on purpose"
        )
    return {name: os.environ[name] for name in names}


def make_stt():
    try:
        from stt_worker.transcriber import Transcriber, TranscriberConfig
        env = _require_env()
        bounds = {name: float(env[name]) for name in STT_AUTO_ENV if name in env}
        stt = Transcriber(TranscriberConfig(
            model_size=env["STT_MODEL"],
            compute_type=env["STT_COMPUTE_TYPE"],
            language=env["STT_LANGUAGE"],
            longest_request_s=bounds.get("STT_LONGEST_REQUEST_S"),
            answer_within_s=bounds.get("STT_ANSWER_WITHIN_S"),
        ))
        logger.info(
            "Whisper STT configured, model not loaded yet (model=%s, compute=%s, cpu)",
            env["STT_MODEL"], env["STT_COMPUTE_TYPE"],
        )
        return stt
    except Exception as e:
        logger.error("STT init failed: %s", e)
        return None


async def handle_transcribe(stt, req):
    if not stt:
        # A failed verdict, not "": "" is a quiet room, and a worker with no model is not
        # one. The verdict is the `done` line that ends every answer; `write_failed` writes
        # it with `ok` false. `text` stays for a reader of the raw protocol; the host, the
        # Rust process that spawned this worker, keys on the verdict.
        write_failed("STT not available", {"text": ""})
        return

    # Not at module scope: a worker whose faster-whisper does not import must still say
    # hello and report STT unavailable.
    from stt_worker.transcriber import SAMPLE_RATE

    audio_b64 = req.get("audio", "")
    sample_rate = req.get("sample_rate", SAMPLE_RATE)
    audio_bytes = base64.b64decode(audio_b64)
    audio = np.frombuffer(audio_bytes, dtype=np.float32)
    text = stt.transcribe(audio, sample_rate=sample_rate)
    write_ok({"text": text})


async def handle_stt_warmup(stt, _req):
    if stt:
        try:
            stt.warmup()
            write_ok()
        except Exception as e:
            logger.error("STT warmup failed: %s", e)
            write_failed(e)
    else:
        write_failed("STT not available")


def main():
    # Before faster-whisper is imported, so a protocol mismatch is reported before the
    # model load: docs/history.md, section One `hello`, one verdict.
    hello("stt")
    logger.info("Starting STT worker (CPU)")

    import platform
    logger.info("Python: %s (%s)", platform.python_version(), sys.executable)

    stt = make_stt()

    handlers = {
        "transcribe": lambda req: handle_transcribe(stt, req),
        "stt_warmup": lambda req: handle_stt_warmup(stt, req),
    }

    run_main_loop(handlers)


if __name__ == "__main__":
    main()
