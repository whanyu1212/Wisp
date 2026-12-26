"""Run the offline Wisp CLI with monotonic timestamps at the RPC output boundary."""

import json
import os
import time
from pathlib import Path

from wisp.cli import main, rpc


def run() -> None:
    """Record only the first frame carrying each fake-provider marker."""
    write = rpc._write_rpc_frame
    first = os.environ["WISP_FAKE_RESPONSE_PREFIX"].encode()
    last = os.environ["WISP_FAKE_RESPONSE_SUFFIX"].encode()
    times: dict[str, int] = {}

    def timed_write(frame: bytes) -> None:
        if first in frame:
            times.setdefault("first", time.monotonic_ns())
        if last in frame:
            times.setdefault("last", time.monotonic_ns())
        write(frame)

    rpc._write_rpc_frame = timed_write
    try:
        main()
    finally:
        Path(os.environ["WISP_PROBE_TIMES"]).write_text(json.dumps(times), encoding="utf-8")


if __name__ == "__main__":
    run()
