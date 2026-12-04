"""Drops Whisper's hallucinated segments by their confidence metadata.

On faint or non-speech audio, such as quiet bleed from a speaker, Whisper can decode
fluent text nobody said. faster-whisper reports three metrics that flag it, once per
decode window (the 30 s of audio Whisper decodes at once): every segment of a window
carries that window's values.

  - no_speech_prob    : model's own P(window is silence). High => not speech.
  - avg_logprob       : mean token log-probability. Very low => low confidence.
  - compression_ratio : text gzip ratio. High => degenerate repetition.

A segment is dropped when any metric crosses its threshold, so the gate keeps or drops
a window's segments together, words that were said among them where the window is
mostly silence: docs/history.md, section The decode skips the pauses in every request
(2026-12-02). When every segment of a request is dropped the transcript is "", which a
caller reads as nobody speaking.

Nothing heavy is imported, so the gate is tested without loading Whisper.
"""

# The hallucination thresholds are faster-whisper's own `WhisperModel.transcribe`
# defaults (1.2.1: `no_speech_threshold`, `log_prob_threshold`,
# `compression_ratio_threshold`). faster-whisper skips a window only when its no-speech
# probability is high and its log probability low, and takes a high compression ratio or a
# low log probability as a cue to retry at a higher temperature; this gate drops a segment
# on any one of the three.
NO_SPEECH_PROB_MAX = 0.6      # drop if the model thinks the segment is silence
AVG_LOGPROB_MIN = -1.0        # drop if decoder confidence is too low
COMPRESSION_RATIO_MAX = 2.4   # drop if text is degenerate / repetitive


def segment_is_hallucination(no_speech_prob, avg_logprob, compression_ratio):
    """True when any of the three metrics crosses its threshold."""
    if no_speech_prob > NO_SPEECH_PROB_MAX:
        return True
    if avg_logprob < AVG_LOGPROB_MIN:
        return True
    if compression_ratio > COMPRESSION_RATIO_MAX:
        return True
    return False


def gate_segments(segments):
    """Join the text of kept segments; return "" if every segment is dropped.

    `segments` is any iterable of objects exposing .text, .no_speech_prob,
    .avg_logprob and .compression_ratio (the faster-whisper Segment shape).
    """
    kept = []
    for seg in segments:
        if segment_is_hallucination(
            seg.no_speech_prob, seg.avg_logprob, seg.compression_ratio
        ):
            continue
        kept.append(seg.text.strip())
    return " ".join(t for t in kept if t).strip()
