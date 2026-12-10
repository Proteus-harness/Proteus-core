"""Scheduling package that always narrows eligible groups to serial."""

from agent_coordination_worker import run_scheduler

run_scheduler("serial", lambda _count, _context: "serial")
