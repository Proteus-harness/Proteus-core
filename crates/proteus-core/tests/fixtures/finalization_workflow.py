"""Small model-free workflow with explicit terminal success/error paths."""
import sys
import time
from pathlib import Path

here = Path(__file__).resolve()
sys.path[:0] = [str(here.parents[4] / "examples/modules"), str(here.parent)]
from component_runtime import ProtocolError, run_component
from workflow_fixture import assistant, initialize


def invoke(_context, method, params):
    if method != "run":
        raise ProtocolError("expected run")
    if params["task"]["text"] == "fail":
        return {"status": "error", "failure": {"message": "synthetic workflow failure", "history": None, "model_failure": None}}
    if params["task"]["text"] == "wait until canceled":
        while not _context.is_cancelled():
            time.sleep(0.01)
        _context.ensure_active()
    return {"status": "success", "result": {"output": {"text": "completed", "metadata": None},
            "new_messages": [assistant("completed")], "history_replacement": None, "compactions": []}}


run_component(initialize, invoke)
