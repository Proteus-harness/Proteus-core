"""Offline model/v1 for scripts/test_tui.py. Never reads account configuration."""
import sys
import time
import uuid
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[4] / "examples/modules"))
from component_runtime import ProtocolError, run_component

DESCRIPTOR = {
    "adapter_id": "tui_fixture", "hosted_tools": [],
    "capabilities": {
        "supports_tools": True, "supports_parallel_tool_calls": False,
        "supports_freeform_tools": False, "supports_streaming": True,
        "supports_json_schema": False, "supports_system_role": True,
        "supports_developer_role": True, "supports_cache_hints": False,
        "supports_reasoning_config": False, "supports_image_input": False,
        "supports_file_input": False, "provider_hosted_tools": [],
        "max_input_tokens": 16_000, "max_output_tokens": 2_048,
    },
}


def initialize(params):
    export = params["exports"][0]
    if (export["slot"], export["contract_version"], export["composition"]) != ("model", "v1", "select_one"):
        raise ProtocolError("expected model/v1")
    identity = {key: export[key] for key in ("slot", "module_id", "contract_version", "composition")}
    return {"protocol_version": "proteus.component/v1", "component_id": params["component_id"], "exports": [
        {**identity, "module_features": ["model.catalog.v1"], "config_schema": None}
    ]}


def invoke(context, method, params):
    if method == "describe":
        return DESCRIPTOR
    if method == "catalog":
        return {"models": [
            {"id": name, "display_name": name, "description": "Local PTY fixture",
             "hidden": False, "reasoning_efforts": [], "default_reasoning_effort": None}
            for name in ("Atlas", "Orion")
        ]}
    if method != "stream":
        raise ProtocolError(f"unexpected model method {method}")

    request = params["request"]
    messages = request["messages"]
    users = [i for i, message in enumerate(messages) if message["role"] == "User"]
    user = "".join(part["payload"].get("Text", {}).get("text", "") for part in messages[users[-1]]["parts"])
    results = [part["payload"]["ToolResult"]["result"] for message in messages[users[-1]+1:]
               for part in message["parts"] if "ToolResult" in part["payload"]]
    item_id = str(uuid.uuid4())
    count = 0
    call = None
    if user == "question" and not results:
        call = {
            "id": str(uuid.uuid4()), "name": "request_user_input", "surface": "function",
            "raw_arguments": None, "args": {"questions": [{
                "id": "city", "header": "Город", "question": "Куда поедем?",
                "options": ["Казань", "Пермь"],
            }]},
        }
        payload = {"ToolCall": {"call": call}}
    else:
        if results:
            answer = "Выбрано · " + (results[-1]["output"] or "нет ответа")
        else:
            turn = 1 + sum(message["role"] == "Assistant" and any(
                "Text" in part["payload"] for part in message["parts"]) for message in messages)
            answer = f'{request["model"]["model"]} · {turn} · {user}'
        parts = ["Начало потока", " → " + answer]
        for index, text in enumerate(parts):
            context.host_call("host.model.emit", {"sequence": count, "event": {"TextDelta": {
                "message_id": item_id, "phase": None, "text": text,
            }}})
            count += 1
            if not index:
                if user == "wait":
                    while not context.is_cancelled():
                        time.sleep(0.01)
                    context.ensure_active()
                if not user.startswith("page-"):
                    time.sleep(0.3)
        payload = {"Text": {"text": "".join(parts)}}
    message = {
        "id": item_id, "role": "Assistant", "phase": None, "name": None,
        "tool_call_id": None, "metadata": None,
        "parts": [{"part_id": str(uuid.uuid4()), "provenance": "model",
                   "scope": "conversation", "payload": payload}],
    }
    return {"event_count": count, "terminal": {"kind": "response", "response": {
        "messages": [message], "tool_calls": [call] if call else [],
        "finish_reason": "ToolCalls" if call else "Stop", "usage": None,
        "end_turn": None, "provider_metadata": None,
    }}}


run_component(initialize, invoke)
