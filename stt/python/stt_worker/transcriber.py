"""Speech to text with faster-whisper, on the CPU.

There is no device parameter: docs/history.md, section STT on the CPU: 4-12x, measured
2026-08-02. The quantization is a setting; the device and the thread count are not. The
model is a setting, and `AUTO` picks it for the machine: docs/history.md, section The
default model is picked for the machine (2026-12-02).
"""

import gc
import logging
import os
import time
from dataclasses import dataclass

import av
import numpy as np
import psutil

from faster_whisper import WhisperModel

from stt_worker.stt_gating import gate_segments

logger = logging.getLogger(__name__)

# Whisper's input rate: every variant is trained at 16 kHz, and `transcribe` resamples
# anything else.
SAMPLE_RATE = 16000

# The CTranslate2 quantizations valid on the CPU. Anything else is coerced to
# `_FALLBACK_COMPUTE` with a warning, not left to CTranslate2 to replace silently.
_COMPUTE_TYPES = {"int8", "int8_float32", "int16", "float32"}
_FALLBACK_COMPUTE = "int8"

# Not a parameter; see the module docstring.
_DEVICE = "cpu"

# The scale the worker pipe divides int16 PCM by (stt/rust/src/pipeline.rs), and the one
# faster-whisper's `decode_audio` divides its s16 output by.
_I16_SCALE = 32768.0

# The model size that is the ladder's pick: the most accurate rung this machine answers
# the longest request with inside the host's answer bound. The ladder is `_LADDER`, the
# candidate models in order, each one a rung; the pick is the model `AUTO` keeps; the host
# is the Rust process that spawns this worker and reads its answers.
AUTO = "auto"

# Most accurate first, by docs/history.md, section The shipped model, measured on an
# accented speaker (2026-11-11). A rung is its English-only build, its build for any other
# language, and its decode of a window of speech (the 30 s of audio Whisper decodes at
# once) in encoder passes of that window, from docs/history.md, section Each model's
# decode per window, against its encoder pass (2026-12-02). A multilingual build is the
# size of its English-only one and takes its ratio.
_LADDER = (
    ("medium.en", "medium", 4.364),
    ("small.en", "small", 5.092),
    ("base", "base", 5.233),
)

# By the fifth pass after a load, the fastest so far was within 10% of the fastest of 30
# in every series of docs/history.md, section Each model's decode per window, against its
# encoder pass (2026-12-02).
_ENCODER_PASSES = 5


def _resample(audio: np.ndarray, sample_rate: int) -> np.ndarray:
    """`audio` at `SAMPLE_RATE`, resampled by libswresample the way faster-whisper's
    `decode_audio` resamples a file, which is the audio the shipped model was chosen on:
    docs/history.md, section The worker resamples the way the shipped model was scored
    (2026-12-02).

    The pipe carries int16 / 32768, so the samples go back to int16 exactly, in the s16
    format a WAV decodes to. One frame (a PyAV `AudioFrame` holding the whole request) and
    `decode_audio`'s 500000-sample groups give the same samples. The resampler is deleted
    and collected as `decode_audio` does: left to the cyclic collector, each one holds its
    buffers for many requests.
    """
    if sample_rate == SAMPLE_RATE:
        return audio
    resampler = av.AudioResampler(format="s16", layout="mono", rate=SAMPLE_RATE)
    frame = av.AudioFrame.from_ndarray(
        np.rint(audio * _I16_SCALE).astype(np.int16).reshape(1, -1),
        format="s16", layout="mono",
    )
    frame.sample_rate = sample_rate
    pcm = b"".join(
        out.to_ndarray().tobytes()
        for out in (*resampler.resample(frame), *resampler.resample(None))
    )
    del resampler
    gc.collect()
    return np.frombuffer(pcm, dtype=np.int16).astype(np.float32) / _I16_SCALE


def _cpu_threads() -> int:
    """One decode thread per CPU this process may run on, and no more than the machine's
    physical cores: docs/history.md, section Whisper decodes on the CPUs the worker may
    run on (2026-12-02).

    Logical CPUs where psutil cannot count cores, 0 (faster-whisper's four) where nothing
    can, and the machine's count where psutil reads no affinity, as on macOS.
    """
    cores = psutil.cpu_count(logical=False) or os.cpu_count() or 0
    process = psutil.Process()
    if not hasattr(process, "cpu_affinity"):
        return cores
    return min(cores, len(process.cpu_affinity()))


def _whisper(model_size: str, compute_type: str, cpu_threads: int) -> WhisperModel:
    return WhisperModel(
        model_size,
        device=_DEVICE,
        compute_type=compute_type,
        cpu_threads=cpu_threads,
    )


def _fastest_encoder_pass(model: WhisperModel) -> float:
    """Seconds of the fastest of `_ENCODER_PASSES` encoder passes over one window.

    A pass costs the same whatever the window holds, so a window of silence times it.
    """
    fe = model.feature_extractor
    mel = fe(np.zeros(fe.n_samples, dtype=np.float32))[:, :fe.nb_max_frames]

    def timed() -> float:
        start = time.perf_counter()
        model.encode(mel)
        return time.perf_counter() - start

    return min(timed() for _ in range(_ENCODER_PASSES))


@dataclass
class TranscriberConfig:
    """Settings for one Transcriber.

    No `device`. The first three have no defaults: `worker_stt.py` takes them from the
    environment. The two bounds are what `AUTO` picks against, and a named model reads
    neither.
    """
    model_size: str      # tiny, base, small, medium (each also .en), large-v3, large-v3-turbo, or AUTO
    compute_type: str    # a CPU quantization; see _COMPUTE_TYPES
    language: str        # a language code; never empty, since nothing here detects one
    longest_request_s: float | None = None   # seconds of audio in the longest request
    answer_within_s: float | None = None     # seconds the host reads an answer within


class Transcriber:
    """Transcribes audio to text using Whisper."""

    def __init__(self, config: TranscriberConfig):
        self.config = config
        self._model: WhisperModel | None = None

    def load(self) -> None:
        """Load the Whisper model once; `transcribe` and `warmup` call it."""
        if self._model is not None:
            return

        compute_type = self._resolve_compute_type()
        cpu_threads = _cpu_threads()
        if self.config.model_size == AUTO:
            model_size, self._model = self._pick(compute_type, cpu_threads)
        else:
            model_size = self.config.model_size
            self._model = _whisper(model_size, compute_type, cpu_threads)
        self._verify_placement()
        logger.info(
            "[STT] Whisper '%s' loaded on %s (%s, %d threads)",
            model_size, _DEVICE, compute_type, cpu_threads,
        )

    def _pick(self, compute_type: str, cpu_threads: int) -> tuple[str, WhisperModel]:
        """`AUTO`'s model: the first rung whose predicted decode of the longest request is
        inside the answer bound, else the last rung.

        The prediction is the request's windows of the model's chunk length, times its
        fastest encoder pass, times the rung's ratio. A rung outside the bound is deleted
        and collected before the next loads, so the walk holds one model at a time.
        """
        longest, bound = self.config.longest_request_s, self.config.answer_within_s
        for english, other, ratio in _LADDER:
            model_size = english if self.config.language == "en" else other
            model = _whisper(model_size, compute_type, cpu_threads)
            windows = longest / model.feature_extractor.chunk_length
            predicted = windows * _fastest_encoder_pass(model) * ratio
            if predicted <= bound or english == _LADDER[-1][0]:
                break
            logger.info(
                "[STT] auto: '%s' predicts %.1f s for the longest request, over %.0f s",
                model_size, predicted, bound,
            )
            del model
            gc.collect()
        logger.info(
            "[STT] auto: '%s' predicts %.1f s for the longest request (%.1f s of audio), "
            "%s %.0f s",
            model_size, predicted, longest, "inside" if predicted <= bound else "over", bound,
        )
        return model_size, model

    def _resolve_compute_type(self) -> str:
        """The quantization to load, coerced to one the CPU can run.

        A warning and not a failure: a bad value must not leave the machine with no
        transcription, and a silent substitute is a latency change nobody sees.
        """
        compute_type = str(self.config.compute_type or "").strip().lower()
        if compute_type not in _COMPUTE_TYPES:
            logger.warning(
                "[STT] compute type %r is not valid on the cpu; using %s instead",
                self.config.compute_type, _FALLBACK_COMPUTE,
            )
            compute_type = _FALLBACK_COMPUTE
        return compute_type

    def _verify_placement(self) -> None:
        """Raise if the model did not land on the CPU.

        The device read back is what CTranslate2 did, not what was asked. A raise, so the
        warmup fails and the host reports STT unavailable instead of a session slow for no
        visible reason; `make_stt()` builds the transcriber and loads nothing.
        """
        actual = getattr(getattr(self._model, "model", None), "device", None)
        if actual is None:
            return  # this CTranslate2 does not expose the device; nothing to check
        if str(actual).strip().lower().split(":")[0] != _DEVICE:
            self._model = None
            raise RuntimeError(
                f"[STT] asked for device {_DEVICE!r} but Whisper loaded on {actual!r}"
            )

    def warmup(self) -> None:
        """Run dummy inference to initialize CTranslate2's caches."""
        self.load()
        dummy = np.zeros(SAMPLE_RATE, dtype=np.float32)  # 1s silence
        # No VAD here: it would hand the encoder none of this silence to warm on.
        segments, _ = self._model.transcribe(dummy, language=self.config.language, vad_filter=False)
        for _ in segments:
            pass

    def transcribe(self, audio: np.ndarray, sample_rate: int = SAMPLE_RATE) -> str:
        """Transcribe float32 audio array to text. Expects 16kHz, resamples if needed."""
        self.load()

        segments, _ = self._model.transcribe(
            _resample(audio, sample_rate),
            language=self.config.language,
            # A socket client's request carries every pause the speaker made, and a decode
            # window over a pause writes text nobody said; clips the length of a listen
            # segment (an utterance, or a piece of a long one, as `listen` sends it) decoded
            # the same either way.
            # docs/history.md, section The decode skips the pauses in every request
            # (2026-12-02).
            vad_filter=True,
            temperature=0.0,  # no fallback ladder — don't raise temp when input is garbage
            condition_on_previous_text=False,  # don't let prior text amplify hallucination
        )
        return gate_segments(segments)
