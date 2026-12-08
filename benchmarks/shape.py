"""Shape an ordered stdio transport without privileged network settings."""

import argparse
import math
import os
import queue
import random
import subprocess
import sys
import threading
import time


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--rtt-ms", type=float, required=True)
    parser.add_argument("--mbps", type=float, required=True)
    parser.add_argument("--jitter-ms", type=float, default=0)
    parser.add_argument("command", nargs=argparse.REMAINDER)
    args = parser.parse_args()
    command = args.command[1:] if args.command[:1] == ["--"] else args.command
    if not command or args.rtt_ms < 0 or args.jitter_ms < 0 or args.mbps <= 0:
        parser.error("provide a transport command and nonnegative latency and positive bandwidth")
    child = subprocess.Popen(command, stdin=subprocess.PIPE, stdout=subprocess.PIPE, bufsize=0)
    packet_size = 4096
    max_flight = (args.rtt_ms / 2 + args.jitter_ms) / 1000
    flight_packets = math.ceil(max_flight * args.mbps * 1e6 / (8 * packet_size))
    # Keep enough packets in flight to reach the configured rate over this delay.
    queue_size = min(flight_packets + 16, 4096)

    def pump(source, destination, seed, close):
        packets = queue.Queue(queue_size)
        jitter = random.Random(seed)

        def collect():
            try:
                due = 0.0
                while data := os.read(source, packet_size):
                    flight = (args.rtt_ms / 2 + jitter.uniform(-args.jitter_ms, args.jitter_ms)) / 1000
                    due = max(due, time.monotonic() + max(0, flight)) + len(data) * 8 / (args.mbps * 1e6)
                    packets.put((due, data))
            finally:
                packets.put(None)

        threading.Thread(target=collect, daemon=True).start()
        try:
            while (packet := packets.get()) is not None:
                due, data = packet
                time.sleep(max(0, due - time.monotonic()))
                pending = memoryview(data)
                while pending:
                    count = os.write(destination, pending)
                    pending = pending[count:]
        except BrokenPipeError:
            pass
        finally:
            if close:
                child.stdin.close()

    upstream = threading.Thread(target=pump,
                                args=(sys.stdin.fileno(), child.stdin.fileno(), 41, True), daemon=True)
    downstream = threading.Thread(target=pump,
                                  args=(child.stdout.fileno(), sys.stdout.fileno(), 42, False), daemon=True)
    upstream.start()
    downstream.start()
    downstream.join()
    return child.wait()


if __name__ == "__main__":
    raise SystemExit(main())
