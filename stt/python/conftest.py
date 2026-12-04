"""Put this module's two import roots on sys.path for pytest.

The worker imports `worker_proto` from worker_core/python and the `stt_worker` package
from stt/python; the caller puts both on PYTHONPATH when it spawns the worker. pytest
spawns nothing, so the tests get them here rather than from a sys.path line per file.
"""

import sys
from pathlib import Path

_STT_PYTHON = Path(__file__).resolve().parent
_WORKER_CORE = _STT_PYTHON.parents[1] / "worker_core" / "python"

for root in (_STT_PYTHON, _WORKER_CORE):
    if str(root) not in sys.path:
        sys.path.insert(0, str(root))
