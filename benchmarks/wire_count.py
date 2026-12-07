"""Count byte-stream traffic without recording synchronized data."""

import json
import os
import subprocess
import sys
import threading


def main():
    output, direction, *command = sys.argv[1:]
    assert direction == "--" and command
    child = subprocess.Popen(command, stdin=subprocess.PIPE, stdout=subprocess.PIPE)
    counts = {"to_peer": 0, "from_peer": 0}

    def pump(source, destination, counter):
        while data := os.read(source, 65536):
            counts[counter] += len(data)
            pending = memoryview(data)
            while pending:
                written = os.write(destination, pending)
                pending = pending[written:]

    def upstream():
        try:
            pump(sys.stdin.fileno(), child.stdin.fileno(), "to_peer")
        finally:
            child.stdin.close()

    writer = threading.Thread(target=upstream, daemon=True)
    writer.start()
    pump(child.stdout.fileno(), sys.stdout.fileno(), "from_peer")
    status = child.wait()
    with open(output, "w") as result:
        json.dump(counts, result)
    return status


if __name__ == "__main__":
    raise SystemExit(main())
