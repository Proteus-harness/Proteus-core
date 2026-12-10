"""Scheduling package that keeps parallelism only for small eligible groups."""

from agent_coordination_worker import run_scheduler

run_scheduler("parallel", lambda count, _context: "parallel" if count <= 4 else "serial")
