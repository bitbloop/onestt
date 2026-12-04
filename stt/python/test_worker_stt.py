"""Tests for worker_stt.

The handlers: `transcribe` and `stt_warmup` each answer when there is no model, because
the caller is blocked on the reply.

The process: importing the worker creates no CUDA context, and nothing in it can ask for
a device. The child process below gets only this module's two import roots on
PYTHONPATH, so an import reaching outside them fails.

Run: python -m pytest stt/python -q   (conftest.py states the import roots)
"""

import asyncio
import os
import subprocess
import sys
import tempfile
from pathlib import Path

import psutil
import pytest

import worker_proto
import worker_stt


class _FakeSTT:
    """Minimal stand-in for Transcriber: records the call, returns fixed text."""

    def __init__(self, text="hello world"):
        self._text = text
        self.calls = []
        self.warmed = False

    def transcribe(self, audio, sample_rate=None):
        self.calls.append((len(audio), sample_rate))
        return self._text

    def warmup(self):
        self.warmed = True


@pytest.fixture
def sent(monkeypatch):
    """Capture the JSON protocol messages the worker writes.

    Patched on `worker_proto` and not on `worker_stt`: the handlers answer through
    `write_ok` / `write_failed`, which write through the module-level `write_json` in
    `worker_proto` itself, so a name bound in this module would catch nothing.
    """
    messages = []
    monkeypatch.setattr(worker_proto, "write_json", messages.append)
    return messages


def _b64_silence(samples=160):
    import base64
    import numpy as np
    return base64.b64encode(np.zeros(samples, dtype=np.float32).tobytes()).decode()


# ---------------------------------------------------------------------------
# The two handlers
# ---------------------------------------------------------------------------

def test_transcribe_decodes_f32_pcm_and_answers_with_text(sent):
    stt = _FakeSTT()
    asyncio.run(worker_stt.handle_transcribe(
        stt, {"audio": _b64_silence(160), "sample_rate": 16000}))

    assert stt.calls == [(160, 16000)], "audio must arrive as f32 samples, not bytes"
    assert sent == [{"type": "done", "ok": True, "text": "hello world"}]


def test_transcribe_without_a_model_says_so_instead_of_answering_silence(sent):
    asyncio.run(worker_stt.handle_transcribe(None, {"audio": _b64_silence()}))

    # It must answer, because the caller is blocked on the reply, and the answer must
    # not be a bare "": that is a quiet room, and a process with no model is not one.
    assert sent == [
        {"type": "done", "ok": False, "error": "STT not available", "text": ""}
    ]


def test_a_real_transcription_carries_no_error_field(sent):
    # The other half: an empty transcript from a working model is a success.
    asyncio.run(worker_stt.handle_transcribe(
        _FakeSTT(""), {"audio": _b64_silence(), "sample_rate": 16000}))

    assert sent == [{"type": "done", "ok": True, "text": ""}], "silence is not an error"


def test_stt_warmup_reports_success(sent):
    stt = _FakeSTT()
    asyncio.run(worker_stt.handle_stt_warmup(stt, {}))

    assert stt.warmed is True
    assert sent == [{"type": "done", "ok": True}]


def test_stt_warmup_reports_failure_instead_of_claiming_success(sent):
    class _Boom:
        def warmup(self):
            raise RuntimeError("model file is missing")

    asyncio.run(worker_stt.handle_stt_warmup(_Boom(), {}))

    assert len(sent) == 1 and sent[0]["ok"] is False
    assert "missing" in sent[0]["error"]


def test_stt_warmup_without_a_model_says_so(sent):
    asyncio.run(worker_stt.handle_stt_warmup(None, {}))

    assert sent == [{"type": "done", "ok": False, "error": "STT not available"}]


# ---------------------------------------------------------------------------
# This process must start while another process holds the GPU
# ---------------------------------------------------------------------------

def test_importing_the_stt_worker_creates_no_cuda_context():
    # The property held is no CUDA context, not "no torch": torch can arrive through
    # ctranslate2, depending on the environment. The child answers in a file, because
    # worker_proto rebinds the child's stdout to stderr on import. docs/history.md,
    # section The guardrail that could not fail (2026-08-27), has why both matter.
    here = Path(worker_stt.__file__).resolve().parent
    repo = here.parents[1]
    env = dict(os.environ)
    env["PYTHONPATH"] = os.pathsep.join([
        str(here), str(repo / "worker_core" / "python"),
    ])
    # What the host hands the worker (stt/rust/src/host.rs), so this measures the real
    # subprocess.
    env["CUDA_VISIBLE_DEVICES"] = ""
    with tempfile.TemporaryDirectory() as tmp:
        answer = Path(tmp) / "cuda.txt"
        probe = Path(tmp) / "probe.py"
        probe.write_text(
            "import sys, pathlib\n"
            "import worker_stt, stt_worker.transcriber\n"
            "n = sum(1 for m in sys.modules if m == 'torch' or m.startswith('torch.'))\n"
            # Guarded: an environment built from this module's requirements has no
            # torch, and the probe must still reach the write below.
            "try:\n"
            "    import torch\n"
            "    importable, initialized, count = True, torch.cuda.is_initialized(), torch.cuda.device_count()\n"
            "except ImportError:\n"
            "    importable, initialized, count = False, False, 0\n"
            "lines = ['torch_modules=%d' % n,\n"
            "         'torch_importable=%s' % importable,\n"
            "         'cuda_initialized=%s' % initialized,\n"
            "         'device_count=%d' % count]\n"
            "pathlib.Path(sys.argv[1]).write_text(chr(10).join(lines), encoding='utf-8')\n",
            encoding="utf-8",
        )
        proc = subprocess.run(
            [sys.executable, str(probe), str(answer)],
            env=env, capture_output=True, text=True, encoding="utf-8", errors="replace",
        )
        assert proc.returncode == 0, f"child failed:\n{proc.stderr}"
        assert answer.is_file(), (
            "the child wrote no answer - it did not reach the end of the probe, and an "
            f"absent file is not an empty one:\n{proc.stderr}"
        )
        found = dict(
            line.split("=", 1)
            for line in answer.read_text(encoding="utf-8").splitlines()
        )

    assert found["cuda_initialized"] == "False", (
        "importing worker_stt initialized a CUDA context - GPU memory taken from "
        "whatever else holds the card, by a process that transcribes on the CPU"
    )
    assert found["device_count"] == "0", (
        f"the worker can see {found['device_count']} card(s) despite "
        'CUDA_VISIBLE_DEVICES="" - the host is not blanking the device out of the '
        "subprocess, so anything this worker loads can reach the card"
    )
    # Held to the environment, not to a number: ctranslate2 imports torch inside a
    # try/except ImportError (4.7.1 and 4.8.2), so torch installed beside the worker
    # must show up, and torch absent must leave no torch module behind.
    if found["torch_importable"] == "True":
        assert int(found["torch_modules"]) > 0, (
            "torch is installed in this environment but the import chain did not reach "
            "it - faster_whisper pulls it in through ctranslate2's guarded import, so "
            "either that guard moved or this worker stopped importing faster_whisper"
        )
    else:
        assert int(found["torch_modules"]) == 0, (
            f"{found['torch_modules']} torch modules loaded in an environment where "
            "`import torch` raises - that is not possible through ctranslate2's guard, "
            "so something else in this worker is reaching for it"
        )


# ---- STT runs on the CPU, with no way to ask for anything else --------------
#
# docs/history.md, section STT on the CPU: 4-12x, measured 2026-08-02. These tests load
# no model.

from stt_worker import transcriber as transcriber_module   # noqa: E402
from stt_worker.transcriber import (                       # noqa: E402
    Transcriber, TranscriberConfig, _COMPUTE_TYPES, _DEVICE,
)


def _compute_type(compute_type):
    """Resolve a quantization without loading a model."""
    return Transcriber(TranscriberConfig(
        model_size="base", compute_type=compute_type, language="en",
    ))._resolve_compute_type()


@pytest.fixture
def stt_env(monkeypatch):
    """Set the three values the caller is supposed to state."""
    def _set(**overrides):
        values = dict(STT_MODEL="base", STT_COMPUTE_TYPE="int8", STT_LANGUAGE="en")
        values.update(overrides)
        for name in worker_stt.STT_ENV + worker_stt.STT_AUTO_ENV:
            monkeypatch.delenv(name, raising=False)
        for name, value in values.items():
            if value is not None:
                monkeypatch.setenv(name, value)
    return _set


def test_the_worker_takes_what_it_runs_from_the_environment(stt_env):
    stt_env()
    stt = worker_stt.make_stt()

    assert isinstance(stt, Transcriber)
    assert stt.config.model_size == "base"
    assert (stt.config.compute_type, stt.config.language) == ("int8", "en")


def test_the_environment_contract_names_no_device(stt_env):
    # A device the caller can state is one the caller can get wrong: "auto",
    # CTranslate2's word for "the card if there is one", is how STT reached the card
    # unnoticed.
    assert "STT_DEVICE" not in worker_stt.STT_ENV
    stt_env()
    assert "device" not in worker_stt._require_env()

    with pytest.raises(TypeError):
        TranscriberConfig(model_size="base", device="cuda",
                          compute_type="int8", language="en")


@pytest.mark.parametrize("missing", ["STT_MODEL", "STT_COMPUTE_TYPE", "STT_LANGUAGE"])
def test_a_missing_value_is_stt_unavailable_not_a_guess(stt_env, missing):
    # No default: a missing value makes `make_stt` return None, the STT-unavailable
    # branch the handlers answer with a failed verdict rather than a quiet room. The
    # verdict is the `done` line that ends every answer.
    stt_env(**{missing: None})
    assert worker_stt.make_stt() is None


def test_the_error_names_the_value_that_is_missing(stt_env):
    stt_env(STT_MODEL=None)
    with pytest.raises(KeyError, match="STT_MODEL"):
        worker_stt._require_env()


_BOUNDS = dict(STT_LONGEST_REQUEST_S="524.288", STT_ANSWER_WITHIN_S="120")


def test_under_auto_the_worker_takes_the_two_bounds_from_the_environment(stt_env):
    stt_env(STT_MODEL="auto", **_BOUNDS)
    stt = worker_stt.make_stt()

    assert stt.config.model_size == "auto"
    assert (stt.config.longest_request_s, stt.config.answer_within_s) == (524.288, 120.0)


@pytest.mark.parametrize("missing", ["STT_LONGEST_REQUEST_S", "STT_ANSWER_WITHIN_S"])
def test_under_auto_a_missing_bound_is_stt_unavailable_not_a_guess(stt_env, missing):
    # The pick, the model `auto` keeps, needs both, and a bound the worker made up is one
    # the host does not hold.
    stt_env(STT_MODEL="auto", **{**_BOUNDS, missing: None})

    assert worker_stt.make_stt() is None
    with pytest.raises(KeyError, match=missing):
        worker_stt._require_env()


def test_a_named_model_needs_neither_bound(stt_env):
    stt_env(STT_MODEL="small.en")
    stt = worker_stt.make_stt()

    assert stt.config.model_size == "small.en"
    assert (stt.config.longest_request_s, stt.config.answer_within_s) == (None, None)


def test_a_half_precision_quantization_is_coerced_not_honoured(stt_env):
    # int8_float16 means nothing without a card, and a consumer's environment file once
    # pinned it. The coercion makes such a value harmless.
    stt_env(STT_COMPUTE_TYPE="int8_float16")
    stt = worker_stt.make_stt()

    assert stt._resolve_compute_type() == "int8"


@pytest.mark.parametrize("compute_type",
                         ["float16", "bfloat16", "int8_float16", "auto", "", "  ", None])
def test_anything_the_cpu_cannot_run_falls_back_to_int8(compute_type):
    assert _compute_type(compute_type) == "int8"


def test_every_compute_type_offered_is_a_cpu_type():
    # A half-precision type in the table would make the coercion above a no-op.
    assert "float16" not in _COMPUTE_TYPES
    assert _COMPUTE_TYPES == {"int8", "int8_float32", "int16", "float32"}


def test_the_only_device_this_module_names_is_the_cpu():
    src = Path(transcriber_module.__file__).read_text(encoding="utf-8")
    assert _DEVICE == "cpu"
    assert "cuda" not in src.lower(), "the module names a card it must not be able to reach"


# ---- Whisper decodes on the CPUs the worker may run on ----------------------
#
# docs/history.md, section Whisper decodes on the CPUs the worker may run on (2026-12-02).
# faster-whisper decodes on four threads unless told otherwise, a thread per logical CPU
# puts two on each core, and a thread per core of the machine oversubscribes a worker held
# to fewer. The loader is replaced by a recorder, so no model loads.


def _load_recorded(monkeypatch):
    """Load a named model through a recorder; answers what Whisper was asked for."""
    asked = {}

    def _record(model_size, **kwargs):
        asked.update(kwargs)
        return object()

    monkeypatch.setattr(transcriber_module, "WhisperModel", _record)
    Transcriber(TranscriberConfig(
        model_size="base", compute_type="int8", language="en",
    )).load()
    return asked


def test_a_worker_held_to_one_cpu_decodes_on_one_thread(monkeypatch):
    process = psutil.Process()
    allowed = process.cpu_affinity()
    process.cpu_affinity(allowed[:1])
    try:
        asked = _load_recorded(monkeypatch)
    finally:
        process.cpu_affinity(allowed)

    assert asked["cpu_threads"] == 1
    assert asked["device"] == "cpu"


@pytest.mark.parametrize("allowed, threads", [
    (list(range(24)), 12),   # every logical CPU of 12 two-thread cores
    ([0, 1], 2),             # held to two of them
    (None, 12),              # a platform where psutil reads no affinity
])
def test_whisper_decodes_on_the_cpus_it_may_run_on_up_to_the_physical_cores(
    monkeypatch, allowed, threads,
):
    monkeypatch.setattr(psutil, "cpu_count", lambda logical=True: 24 if logical else 12)
    if allowed is None:
        monkeypatch.delattr(psutil.Process, "cpu_affinity")
    else:
        monkeypatch.setattr(psutil.Process, "cpu_affinity", lambda self: allowed)

    asked = _load_recorded(monkeypatch)

    assert asked["cpu_threads"] == threads
    assert asked["device"] == "cpu"


# ---- The worker resamples the way the shipped model was scored --------------
#
# docs/history.md, section The worker resamples the way the shipped model was scored
# (2026-12-02). These tests load no model.

import av                                                    # noqa: E402
import numpy as np                                           # noqa: E402
from faster_whisper import decode_audio                      # noqa: E402

from stt_worker.transcriber import SAMPLE_RATE, _resample   # noqa: E402


@pytest.fixture
def decoded(monkeypatch):
    """`decode_audio` of int16 samples written as a 16-bit mono WAV.

    faster-whisper 1.2.1 passes `metadata_errors` to `av.open`, which PyAV 19 no longer
    takes. It governs how container metadata is read, not the samples, so it is dropped.
    """
    import io
    import wave

    av_open = av.open
    monkeypatch.setattr(
        av, "open",
        lambda file, mode="r", metadata_errors=None, **kw: av_open(file, mode=mode, **kw))

    def _decode(pcm, rate):
        wav = io.BytesIO()
        with wave.open(wav, "wb") as w:
            w.setnchannels(1)
            w.setsampwidth(2)
            w.setframerate(rate)
            w.writeframes(pcm.astype("<i2").tobytes())
        wav.seek(0)
        return decode_audio(wav, sampling_rate=SAMPLE_RATE)
    return _decode


def _request(pcm):
    """What the worker pipe carries for int16 samples (stt/rust/src/pipeline.rs)."""
    return pcm.astype(np.float32) / 32768.0


def _noise(rate, seconds):
    # Full band, so the anti-alias filter has something above 8 kHz to remove. 12 s at
    # 44.1 kHz and above crosses `decode_audio`'s 500000-sample frame groups.
    return np.random.default_rng(rate).integers(
        -20000, 20000, int(rate * seconds), dtype=np.int16)


class _Recorder:
    """In place of the model: keeps what `transcribe` hands it and decodes nothing, so
    `Transcriber.transcribe`'s own path is what a test holds."""

    def transcribe(self, audio, **options):
        self.audio, self.options = audio, options
        return iter(()), None


def _recorded():
    """A Transcriber whose model is a `_Recorder`; no model loads."""
    stt = Transcriber(TranscriberConfig(
        model_size="base", compute_type="int8", language="en",
    ))
    stt._model = _Recorder()
    return stt


@pytest.mark.parametrize("rate", [48000, 44100])
def test_a_request_is_resampled_as_decode_audio_resamples_a_file(decoded, rate):
    pcm = _noise(rate, 12)
    expected = decoded(pcm, rate)

    heard = _resample(_request(pcm), rate)

    assert heard.dtype == np.float32
    assert heard.shape == expected.shape == (12 * SAMPLE_RATE,)
    assert np.array_equal(heard, expected), (
        f"{np.count_nonzero(heard != expected)} of {len(expected)} samples differ from "
        f"decode_audio's at {rate} Hz - Whisper does not hear what the model was scored on"
    )


def test_a_request_at_whisper_rate_is_not_resampled():
    audio = _request(_noise(SAMPLE_RATE, 1))
    assert _resample(audio, SAMPLE_RATE) is audio


def test_the_model_hears_the_resampled_request(decoded):
    stt = _recorded()
    pcm = _noise(48000, 2)

    assert stt.transcribe(_request(pcm), sample_rate=48000) == ""
    assert np.array_equal(stt._model.audio, decoded(pcm, 48000))


# ---- The decode skips the pauses in every request ---------------------------
#
# docs/history.md, section The decode skips the pauses in every request (2026-12-02).


@pytest.mark.parametrize("seconds", [2, 45])
def test_whisper_skips_the_pauses_in_every_request(seconds):
    # A listen segment's length (an utterance, or a piece of a long one, as `listen` sends
    # it) and one past a decode window (the 30 s of audio Whisper decodes at once): the
    # filter was measured on both, at faster-whisper's own VAD parameters, with the options
    # beside it.
    stt = _recorded()
    stt.transcribe(np.zeros(seconds * SAMPLE_RATE, dtype=np.float32))

    assert stt._model.options == {
        "language": "en",
        "vad_filter": True,
        "temperature": 0.0,
        "condition_on_previous_text": False,
    }, f"a {seconds} s request is not decoded the way the pauses were measured"


# ---- The default model is picked for the machine ----------------------------
#
# docs/history.md, section The default model is picked for the machine (2026-12-02). The
# longest request is 16 MiB of int16 at 16 kHz, 524.288 s, and the bound 120 s. No model
# loads: a stand-in is built in its place, and its encoder passes move a clock the test owns.

import weakref                                                 # noqa: E402
from types import SimpleNamespace                              # noqa: E402

from faster_whisper.feature_extractor import FeatureExtractor  # noqa: E402


@pytest.fixture
def walk(monkeypatch, caplog):
    """Load a Transcriber over stand-in models whose encoder pass takes the seconds the
    test gives each name, the first pass after a load twice that. Answers each name built,
    with how many models were alive when it was, and the model kept."""
    clock = SimpleNamespace(now=0.0)
    monkeypatch.setattr(transcriber_module, "time",
                        SimpleNamespace(perf_counter=lambda: clock.now))
    caplog.set_level("INFO", logger=transcriber_module.__name__)

    def _walk(pass_s, model_size="auto", language="en"):
        built, refs = [], []

        class _Whisper:
            feature_extractor = FeatureExtractor()

            def __init__(self, name, **options):
                built.append((name, sum(ref() is not None for ref in refs)))
                refs.append(weakref.ref(self))
                self.name, self.passes = name, 0

            def encode(self, mel):
                self.passes += 1
                clock.now += pass_s[self.name] * (2 if self.passes == 1 else 1)

        monkeypatch.setattr(transcriber_module, "WhisperModel", _Whisper)
        stt = Transcriber(TranscriberConfig(
            model_size=model_size, compute_type="int8", language=language,
            longest_request_s=524.288, answer_within_s=120.0,
        ))
        stt.load()
        return built, stt._model
    return _walk


def test_auto_keeps_the_most_accurate_model_the_machine_answers_in_time_with(walk, caplog):
    # 17.476 windows x 1.5 s x 4.364 is 114.4 s: inside 120 s on the fastest pass, and
    # outside it on the first pass or the mean of five.
    built, kept = walk({"medium.en": 1.5})

    assert built == [("medium.en", 0)]
    assert kept.passes == 5, "timed over the passes the cost section found the fastest in"
    assert "'medium.en' predicts 114.4 s for the longest request (524.3 s of audio), " \
           "inside 120 s" in caplog.text


def test_auto_steps_down_past_a_model_the_machine_is_too_slow_for(walk):
    # medium.en predicts 152.5 s, small.en 44.5 s.
    built, kept = walk({"medium.en": 2.0, "small.en": 0.5})

    assert [name for name, _ in built] == ["medium.en", "small.en"]
    assert kept.name == "small.en"
    assert built[1][1] == 0, "medium.en was still loaded when small.en was built"


def test_auto_keeps_the_smallest_model_where_none_is_in_time_and_says_so(walk, caplog):
    # base predicts 182.9 s: no rung, none of the candidate models `auto` tries, fits, and
    # the last one is what the machine has.
    built, kept = walk({"medium.en": 10.0, "small.en": 5.0, "base": 2.0})

    assert built == [("medium.en", 0), ("small.en", 0), ("base", 0)]
    assert kept.name == "base"
    assert "'base' predicts 182.9 s for the longest request (524.3 s of audio), over 120 s" \
           in caplog.text


def test_auto_walks_the_multilingual_builds_for_another_language(walk):
    # An English-only build would force English on a German speaker.
    built, kept = walk({"medium": 2.0, "small": 0.5}, language="de")

    assert [name for name, _ in built] == ["medium", "small"]
    assert kept.name == "small"


def test_a_named_model_loads_as_named_and_times_nothing(walk):
    built, kept = walk({}, model_size="small.en")

    assert built == [("small.en", 0)]
    assert kept.passes == 0


# ---- A host with no server hands the worker what it requires -----------------
#
# stt/examples/transcribe_file.py spawns the worker itself. It is a host and imports
# nothing of the worker, so it copies `AUTO` and the two bound names; these tests hold both
# copies. Loading it runs no worker: `main` runs under `__main__` only.

import importlib.util                                          # noqa: E402

from stt_worker.transcriber import AUTO                        # noqa: E402

_EXAMPLE = Path(__file__).resolve().parents[1] / "examples" / "transcribe_file.py"


def _example():
    """The example as a module, loaded by its path."""
    spec = importlib.util.spec_from_file_location("transcribe_file", _EXAMPLE)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def test_the_example_hands_auto_the_two_bounds_it_picks_against(monkeypatch):
    # Cleared first, so every value the worker reads is one the example set.
    for name in worker_stt.STT_ENV + worker_stt.STT_AUTO_ENV:
        monkeypatch.delenv(name, raising=False)
    args = SimpleNamespace(model=AUTO, compute_type="int8", language="en", answer_within=30.0)
    for name, value in _example().worker_env(args, 12.5).items():
        monkeypatch.setenv(name, value)

    stt = worker_stt.make_stt()

    assert stt is not None, "the worker refused the environment the example builds"
    assert stt.config.model_size == AUTO
    assert (stt.config.longest_request_s, stt.config.answer_within_s) == (12.5, 30.0)


def test_the_example_blanks_the_gpu_out_of_the_worker_as_the_host_does():
    # stt/README.md, section STT is CPU-only, by construction: the host gives the worker
    # CUDA_VISIBLE_DEVICES="", and this host spawns the same worker.
    args = SimpleNamespace(model="small.en", compute_type="int8", language="en",
                           answer_within=None)
    assert _example().worker_env(args, 1.0)["CUDA_VISIBLE_DEVICES"] == ""


def test_the_example_refuses_auto_without_an_answer_bound_before_it_reads_the_wav(
        monkeypatch, capsys):
    example = _example()

    def _spawn(*args, **kwargs):
        raise AssertionError("the example spawned a worker")

    monkeypatch.setattr(example.subprocess, "Popen", _spawn)
    monkeypatch.setattr(sys, "argv", ["transcribe_file.py", "--model", AUTO, "no-such.wav"])

    with pytest.raises(SystemExit) as exited:
        example.main()

    assert exited.value.code == 2
    assert "--answer-within" in capsys.readouterr().err
