"""Explicit v22/v1 selection benchmark fixture; no model and no tool execution."""
import json
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "modules"))
from component_runtime import ProtocolError, run_component

variant = None


def initialize(params):
    global variant
    exports = []
    for export in params["exports"]:
        variant = export["module_config"]["variant"]
        expected = {"baseline": "v22", "candidate": "v1"}.get(variant)
        if expected is None or (export["slot"], export["module_id"], export["contract_version"]) != (
            "workflow", "perf.selection", expected
        ):
            raise ProtocolError("unexpected selection benchmark binding")
        exports.append({key: export[key] for key in (
            "slot", "module_id", "contract_version", "composition"
        )} | {"module_features": [], "config_schema": None})
    return {"protocol_version": "proteus.component/v1", "component_id": params["component_id"], "exports": exports}


def wire_size(value):
    return len(json.dumps(value, ensure_ascii=False, separators=(",", ":")).encode("utf-8"))


def invoke(context, method, params):
    context.ensure_active()
    if method != "run":
        raise ProtocolError("unexpected selection benchmark method")
    task = params["task"]
    selected = context.host_call("host.tools.select", {
        "request": {"task": task, "cwd": task["cwd"], "reason": "before_model_request", "phase": "execute"}
    })
    response_bytes = wire_size(selected)
    if variant == "baseline":
        if set(selected) != {"tools", "metadata"}:
            raise ProtocolError("expected v22 selection response")
        output = selected
        candidates = context.host_call("host.tools.visible", {"cwd": task["cwd"]})
        response_bytes += wire_size(candidates)
    else:
        if set(selected) != {"output", "candidates"}:
            raise ProtocolError("expected v23 selection snapshot")
        output = selected["output"]
        candidates = selected["candidates"]
        if any(set(candidate) != {"name", "safety"} for candidate in candidates):
            raise ProtocolError("candidate must contain only name and safety")
    selected_names = [tool["name"] for tool in output["tools"]]
    candidate_names = [tool["name"] for tool in candidates]
    expected = [f"probe_{index:04}" for index in range(int(task["text"]))]
    if selected_names != expected or candidate_names != expected or output["metadata"] is not None:
        raise ProtocolError("selection semantics changed")
    metadata = {
        "selected": len(selected_names),
        "candidates": len(candidate_names),
        "has_hidden": bool(set(candidate_names) - set(selected_names)),
        "selection_callbacks": 1,
        "visibility_callbacks": int(variant == "baseline"),
        "response_body_bytes": response_bytes,
    }
    return {"status": "success", "result": {
        "output": {"text": "selection completed", "metadata": metadata},
        "new_messages": [], "history_replacement": None, "compactions": [],
    }}


run_component(initialize, invoke)
