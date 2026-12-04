# The STT worker package: the faster-whisper wrapper (`transcriber.py`) and the
# hallucination gate on its segments, the pieces of text Whisper decodes (`stt_gating.py`).
#
# No imports here: the tests import `stt_gating` without paying for faster-whisper and
# numpy. Nothing this package imports may create a CUDA context;
# `test_importing_the_stt_worker_creates_no_cuda_context` holds it.
