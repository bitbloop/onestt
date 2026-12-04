"""Mock worker that dies after CRASH_AFTER requests (default 1), for crash_recovery.rs.

Its hello is written by hand, and its number is held to `worker_core::PROTOCOL` by
`worker::tests::the_mocks_announce_the_protocol_this_host_accepts`, which says why.
"""

import json
import os
import sys

CRASH_AFTER = int(os.environ.get("CRASH_AFTER", "1"))
count = 0


if __name__ == "__main__":
    print(json.dumps({"type": "hello", "protocol": 1, "worker": "crash"}), flush=True)
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        count += 1
        try:
            request = json.loads(line)
            if count > CRASH_AFTER:
                # Crash: exit without sending done
                sys.exit(1)
            print(json.dumps({"type": "done", "text": f"response_{count}"}), flush=True)
        except Exception as e:
            print(json.dumps({"type": "error", "message": str(e)}), flush=True)
            print(json.dumps({"type": "done"}), flush=True)
