"""Print applied changes and report observation gaps from Fileroach's event stream."""

import json
import sys


for line in sys.stdin:
    event = json.loads(line)
    match event["type"]:
        case "change":
            change = event["change"]
            if change["action"] == "conflict":
                print("Conflict", event["root"], change["path"], change["conflict"])
            else:
                print("Applied", event["root"], change["path"], change["operation_id"],
                      change["before"], change["after"])
        case "barrier":
            print("Both filesystems acknowledged the observed synchronization boundary")
        case "gap":
            print("Event history incomplete. Read current state and establish a new flush boundary.",
                  file=sys.stderr)
        case "ready":
            print("Initial reconciliation finished", event["conflicts"])
        case "disconnected":
            print("Remote disconnected. Fileroach is retrying.", event["message"], file=sys.stderr)
