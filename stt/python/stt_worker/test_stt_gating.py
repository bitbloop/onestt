"""Tests for stt_gating: which segments the gate keeps and which it drops.

Run: python -m pytest stt/python -q   (conftest.py states the import roots)
"""

from stt_worker.stt_gating import (
    segment_is_hallucination,
    gate_segments,
    NO_SPEECH_PROB_MAX,
    AVG_LOGPROB_MIN,
    COMPRESSION_RATIO_MAX,
)


class _Seg:
    """Minimal faster-whisper Segment stand-in."""

    def __init__(self, text, no_speech_prob=0.0, avg_logprob=0.0, compression_ratio=1.0):
        self.text = text
        self.no_speech_prob = no_speech_prob
        self.avg_logprob = avg_logprob
        self.compression_ratio = compression_ratio


# Metrics of a clean, confident speech segment.
_GOOD = dict(no_speech_prob=0.05, avg_logprob=-0.3, compression_ratio=1.4)


# ===========================================================================
# segment_is_hallucination — keep the good
# ===========================================================================

def test_confident_speech_is_kept():
    assert not segment_is_hallucination(**_GOOD)


def test_boundary_values_kept():
    # Exactly-at-threshold must NOT drop (strict comparisons only).
    assert not segment_is_hallucination(NO_SPEECH_PROB_MAX, AVG_LOGPROB_MIN, COMPRESSION_RATIO_MAX)


# ===========================================================================
# segment_is_hallucination — drop the garbage (each metric in isolation)
# ===========================================================================

def test_high_no_speech_prob_dropped():
    m = dict(_GOOD); m["no_speech_prob"] = 0.85
    assert segment_is_hallucination(**m)


def test_low_avg_logprob_dropped():
    m = dict(_GOOD); m["avg_logprob"] = -1.5
    assert segment_is_hallucination(**m)


def test_high_compression_ratio_dropped():
    m = dict(_GOOD); m["compression_ratio"] = 3.0
    assert segment_is_hallucination(**m)


def test_just_over_each_threshold_dropped():
    assert segment_is_hallucination(NO_SPEECH_PROB_MAX + 0.001, AVG_LOGPROB_MIN, COMPRESSION_RATIO_MAX)
    assert segment_is_hallucination(NO_SPEECH_PROB_MAX, AVG_LOGPROB_MIN - 0.001, COMPRESSION_RATIO_MAX)
    assert segment_is_hallucination(NO_SPEECH_PROB_MAX, AVG_LOGPROB_MIN, COMPRESSION_RATIO_MAX + 0.001)


# ===========================================================================
# gate_segments — assembly behavior
# ===========================================================================

def test_all_good_segments_joined():
    segs = [_Seg("hello", **_GOOD), _Seg("world", **_GOOD)]
    assert gate_segments(segs) == "hello world"


def test_text_is_stripped_and_joined_single_space():
    segs = [_Seg("  hello  ", **_GOOD), _Seg(" there ", **_GOOD)]
    assert gate_segments(segs) == "hello there"


def test_bad_segment_dropped_good_kept():
    segs = [
        _Seg("real speech", **_GOOD),
        _Seg("garbage", no_speech_prob=0.9, avg_logprob=-0.2, compression_ratio=1.2),
    ]
    assert gate_segments(segs) == "real speech"


def test_all_dropped_returns_empty_string():
    segs = [
        _Seg("noise one", no_speech_prob=0.9),
        _Seg("noise two", avg_logprob=-2.0),
        _Seg("noise three", compression_ratio=5.0),
    ]
    assert gate_segments(segs) == ""


def test_empty_input_returns_empty_string():
    assert gate_segments([]) == ""


def test_kept_but_whitespace_only_text_produces_empty():
    # A segment that passes gating but is only whitespace must not leave a stray space.
    segs = [_Seg("   ", **_GOOD)]
    assert gate_segments(segs) == ""


def test_mixed_middle_dropped_preserves_order():
    segs = [
        _Seg("first", **_GOOD),
        _Seg("dropme", no_speech_prob=0.95),
        _Seg("third", **_GOOD),
    ]
    assert gate_segments(segs) == "first third"
