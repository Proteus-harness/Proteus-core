#!/usr/bin/env python3
"""Delay only the second cold reader in a synthetic test workspace."""
import os
import sys
import time
from pathlib import Path

root = Path(__file__).resolve().parent
if (root / "first-reader").exists() and not (root / "release-reader").exists():
    (root / "waiting-reader").touch()
    deadline = time.monotonic() + 8
    while not (root / "release-reader").exists():
        if not root.exists() or time.monotonic() >= deadline:
            sys.exit(1)
        time.sleep(0.01)
    (root / "released-reader").touch()
else:
    (root / "first-reader").touch()

worker = os.readlink(root / "private-worker")
os.execv(worker, [worker])
