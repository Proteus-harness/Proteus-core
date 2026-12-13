"""Exercise an ordinary task call and the selected detached child Workflow."""
import json
import sys
import time
import uuid
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[4] / "examples/modules"))
from component_runtime import ProtocolError, run_component


def initialize(params):
    exports = []
    for export in params["exports"]:
        if (export["slot"], export["contract_version"]) != ("workflow", "v1"):
            raise ProtocolError("expected workflow/v1")
        exports.append({key: export[key] for key in ("slot", "module_id", "contract_version", "composition")}
                       | {"module_features": [], "config_schema": None})
    return {"protocol_version": "proteus.component/v1", "component_id": params["component_id"], "exports": exports}


def success(text, metadata=None, messages=None):
    return {"status": "success", "result": {
        "output": {"text": text, "metadata": metadata}, "new_messages": messages or [],
        "history_replacement": None, "compactions": [],
    }}


def invoke(context, method, params):
    if method != "run":
        raise ProtocolError("expected run")
    runtime = params["runtime"]
    execution_id = runtime["execution_id"]
    uuid.UUID(execution_id)
    task = params["task"]
    if sys.argv[1] == "child":
        if runtime["conversation"] is not None or params["history"]:
            raise ProtocolError("parent conversation leaked into child")
        if runtime["permission_mode"] != "normal":
            raise ProtocolError("child may not automatically approve tool calls")
        if context.host_call("host.tools.visible", {"cwd": task["cwd"]}):
            raise ProtocolError("child gained access to unconfigured tools")
        marker = Path(sys.argv[2])
        initial = marker.with_suffix(".writing")
        initial.write_text(execution_id)
        initial.replace(marker)
        if task["text"] == "hold":
            try:
                while not context.is_cancelled():
                    time.sleep(0.01)
                context.ensure_active()
            finally:
                marker.with_suffix(".canceled").touch()
        return success(f"child {execution_id}: {task['text']}")

    if runtime["conversation"] is None:
        raise ProtocolError("expected normal parent turn")
    args = {"agent_type": "inspect", "prompt": task["text"]}
    if task["text"].startswith("resume "):
        args["task_id"] = task["text"].removeprefix("resume ")
    call = {"id": str(uuid.uuid4()), "name": "task", "args": args,
            "surface": "function", "raw_arguments": None}
    result = context.host_call("host.tools.execute_batch", {"task": task, "calls": [call]})[0]
    text = result["output"] if result["ok"] else result["error"]
    metadata = {"tool": result["metadata"], "parent_execution_id": execution_id, "ok": result["ok"]}
    output = {"text": text, "metadata": metadata}
    context.host_call("host.events.emit", {"event": {"TurnFinished": {"output": output}}})
    message = {"id": str(uuid.uuid4()), "role": "Assistant", "phase": None,
               "parts": [{"part_id": str(uuid.uuid4()), "provenance": "model", "scope": "conversation",
                          "payload": {"Text": {"text": text}}}],
               "name": None, "tool_call_id": None, "metadata": None}
    return success(text, metadata, [message])


run_component(initialize, invoke)
