"""Model/v1 fixture: request one named tool, then report its result."""
import sys
import uuid
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[4] / "examples/modules"))
from component_runtime import ProtocolError, run_component

if len(sys.argv) != 2 or sys.argv[1] not in ("code_mode", "fixture__echo"):
    raise SystemExit("expected code_mode or fixture__echo")
TOOL = sys.argv[1]
settings = {}


def initialize(params):
    global settings
    export = params["exports"][0]
    if (export["slot"], export["contract_version"], export["composition"]) != ("model", "v1", "select_one"):
        raise ProtocolError("expected model/v1")
    settings = export["module_config"]
    if TOOL == "fixture__echo":
        # The MCP fixture requires its descriptor at startup, not on first describe.
        settings = {"descriptor": settings["descriptor"]}
    return {"protocol_version": "proteus.component/v1", "component_id": params["component_id"], "exports": [
        {**{key: export[key] for key in ("slot", "module_id", "contract_version", "composition")},
         "module_features": [], "config_schema": None}
    ]}


def result_text(results):
    if TOOL == "fixture__echo":
        return "MCP result:\n" + results[-1]["output"]
    if len(results) != 1:
        raise ProtocolError("nested tool results leaked into model history")
    if settings.get("fail_after_result"):
        raise ProtocolError("synthetic model failure after script")
    result = results[0]
    return result["output"] or result.get("error") or "script finished"


def invoke(context, method, params):
    if method == "describe":
        return settings["descriptor"]
    if method in ("catalog", "quota"):
        return None
    if method != "stream":
        raise ProtocolError("expected model stream")
    request = params["request"]
    results = [part["payload"]["ToolResult"]["result"] for message in request["messages"]
               for part in message["parts"] if "ToolResult" in part["payload"]]
    if results:
        call = None
        payload = {"Text": {"text": result_text(results)}}
    else:
        if not any(tool["name"] == TOOL for tool in request["tools"]):
            raise ProtocolError("script tool is not exposed" if TOOL == "code_mode"
                                else "actual discovered MCP tool is not exposed")
        call = {"id": str(uuid.uuid4()), "name": TOOL,
                "args": {"code": settings["code"]} if TOOL == "code_mode" else {},
                "surface": "function", "raw_arguments": None}
        payload = {"ToolCall": {"call": call}}
    message = {"id": str(uuid.uuid4()), "role": "Assistant", "phase": None,
               "name": None, "tool_call_id": None, "metadata": None,
               "parts": [{"part_id": str(uuid.uuid4()), "provenance": "model",
                          "scope": "conversation", "payload": payload}]}
    return {"event_count": 0, "terminal": {"kind": "response", "response": {
        "messages": [message], "tool_calls": [call] if call else [],
        "finish_reason": "ToolCalls" if call else "Stop", "usage": None,
        "end_turn": None, "provider_metadata": None,
    }}}


run_component(initialize, invoke)
