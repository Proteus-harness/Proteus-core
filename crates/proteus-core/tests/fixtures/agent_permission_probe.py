"""Real process peer, simulated network tool: no network access."""
import sys
import uuid
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[4] / "examples/modules"))
from component_runtime import ProtocolError, run_component


def initialize(params):
    exports = [{k: item[k] for k in ("slot", "module_id", "contract_version", "composition")}
               | {"module_features": [], "config_schema": None} for item in params["exports"]]
    return {"protocol_version": "proteus.component/v1", "component_id": params["component_id"],
            "exports": exports}


def invoke(context, method, params):
    if method == "list":
        return {"result": [{"spec": {
            "name": "web_fetch", "description": "Local probe",
            "input_schema": {"type": "object"}, "safety": "Network",
            "surface": {"kind": "function", "strict": False, "output_schema": None},
            "supports_parallel_tool_calls": False, "timeout_ms": 5000, "metadata": {}},
            "model_visible": True, "user_command": None}]}
    if method == "invoke":
        return {"result": {"call_id": params["call"]["id"], "ok": True, "output": "executed",
                           "content": [], "error": None, "metadata": {}}}
    if method == "evaluate_visibility":
        return {"result": "Allow"}
    if method == "evaluate":
        return {"result": {params["call"]["args"]["decision"]: {"reason": "peer policy"}}}
    if method != "run":
        raise ProtocolError("unexpected probe method")
    task = params["task"]
    call = {"id": str(uuid.uuid4()), "name": "web_fetch", "args": {"decision": task["text"]},
            "surface": "function", "raw_arguments": None}
    result = context.host_call("host.tools.execute_batch", {"task": task, "calls": [call]})[0]
    text = result["output"] if result["ok"] else "blocked"
    output = {"text": params["runtime"]["permission_mode"] + ":" + text, "metadata": None}
    context.host_call("host.events.emit", {"event": {"TurnFinished": {"output": output}}})
    message = {"id": str(uuid.uuid4()), "role": "Assistant", "phase": None,
               "parts": [{"part_id": str(uuid.uuid4()), "provenance": "model", "scope": "conversation",
                          "payload": {"Text": {"text": output["text"]}}}],
               "name": None, "tool_call_id": None, "metadata": None}
    return {"status": "success", "result": {"output": output, "new_messages": [message],
                                            "history_replacement": None, "compactions": []}}


run_component(initialize, invoke)
