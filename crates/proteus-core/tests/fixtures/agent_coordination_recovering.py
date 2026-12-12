"""Lose the first scheduling reply. Only a later batch may start a new generation."""
import os
import sys
from pathlib import Path

from agent_coordination_worker import run_scheduler


def schedule(_count, _context):
    marker = Path(sys.argv[1]).with_suffix(".crashed")
    if not marker.exists():
        marker.touch()
        os._exit(23)
    return "parallel"


run_scheduler("small_batches", schedule)
