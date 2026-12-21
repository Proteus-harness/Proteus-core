#!/usr/bin/env python3
"""A local stdio peer which delays otherwise normal steering acknowledgements."""
import json
import queue
import sys
import threading
from pathlib import Path

root = Path(sys.argv[sys.argv.index("--cwd") + 1])
total = int(sys.argv[sys.argv.index("--steering-count") + 1])
primary = json.loads(sys.stdin.readline())
assert primary["type"] == "send" and primary["text"] == "ordinary primary"
incoming = queue.Queue()


def read_sends():
    for _ in range(total):
        line = sys.stdin.readline()
        if not line:
            incoming.put(None)
            return
        incoming.put(json.loads(line))


def reply(request, output):
    print(json.dumps({
        "type": "response", "id": request["id"], "ok": True,
        "output": output, "error": None,
    }), flush=True)


threading.Thread(target=read_sends, daemon=True).start()
received = 0
pending = []
sent_first = False
with (root / "received").open("w", buffering=1) as log:
    while True:
        try:
            request = incoming.get(timeout=0.005)
        except queue.Empty:
            pass
        else:
            if request is None:
                break
            assert request["type"] == "send"
            log.write(json.dumps(request["text"]) + "\n")
            pending.append(request)
            received += 1
        if not sent_first and pending and (root / "acknowledge_one").exists():
            reply(pending.pop(0), {"queued": True, "accepted": True})
            sent_first = True
        if (root / "acknowledge").exists():
            for request in pending:
                reply(request, {"queued": True, "accepted": True})
            pending.clear()
            if received == total:
                reply(primary, {"text": "completed", "metadata": None})
                break
