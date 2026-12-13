"""Ordinary process Workflow batch and child overlap probe."""

import json
import os
import sys
import time
import uuid
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[4] / "examples/modules"))
from component_runtime import ProtocolError, run_component

fixture_role = sys.argv[1]


def initialize(params):
    expected = {"slot": "workflow", "module_id": "coordination_probe", "contract_version": "v1"}
    exports = params.get("exports", [])
    if len(exports) != 1 or any(exports[0].get(key) != value for key, value in expected.items()):
        raise ProtocolError("unexpected probe workflow")
    return {
        "protocol_version": "proteus.component/v1",
        "component_id": params["component_id"],
        "exports": [{**expected, "composition": "select_one", "module_features": [], "config_schema": None}],
    }


def record(workspace, phase, label):
    with (workspace / "child-order").open("a", encoding="utf-8") as output:
        output.write(f"{phase}:{label}\n")


def child(task):
    workspace = Path(task["cwd"])
    label = task["text"]
    if label not in ("first", "second"):
        raise ProtocolError("unexpected child prompt")
    other = "second" if label == "first" else "first"
    record(workspace, "start", label)
    (workspace / f"started-{label}").touch()
    deadline = time.monotonic() + 2
    while not (workspace / f"started-{other}").exists() and time.monotonic() < deadline:
        time.sleep(0.02)
    record(workspace, "end", label)
    return label


def parent(context, task):
    calls = [
        {
            "id": str(uuid.uuid4()),
            "name": "task",
            "args": {"agent_type": "probe", "description": "test child", "prompt": label},
            "surface": "function",
            "raw_arguments": None,
        }
        for label in ("first", "second")
    ]
    results = context.host_call("host.tools.execute_batch", {"task": task, "calls": calls})
    labels = {call["id"]: call["args"]["prompt"] for call in calls}
    return json.dumps([[labels[result["call_id"]], result["ok"],
                        result["output"] if result["ok"] else result["error"]] for result in results])


def invoke(context, method, params):
    if method != "run":
        raise ProtocolError("unexpected method")
    task = params["task"]
    if fixture_role == "detached":
        runtime = params["runtime"]
        if runtime["conversation"] is not None or params["history"]:
            raise ProtocolError("detached child received a conversation")
        workspace = Path(task["cwd"])
        execution_id = str(uuid.UUID(runtime["execution_id"]))
        with (workspace / "child-executions").open("a", encoding="utf-8") as output:
            output.write(json.dumps([task["text"], execution_id]) + "\n")
        if task["text"] == "first" and (workspace / "lose-first-reply").exists():
            (workspace / "lose-first-reply").unlink()
            os._exit(24)
        return {"status": "success", "result": {
            "output": {"text": child(task), "metadata": None}, "new_messages": [],
            "history_replacement": None, "compactions": [],
        }}
    text = child(task) if fixture_role == "child" else parent(context, task)
    output = {"text": text, "metadata": None}
    context.host_call("host.events.emit", {"event": {"TurnFinished": {"output": output}}})
    assistant = {
        "id": str(uuid.uuid4()), "role": "Assistant", "phase": None,
        "parts": [{"part_id": str(uuid.uuid4()), "provenance": "model", "scope": "conversation",
                   "payload": {"Text": {"text": text}}}],
        "name": None, "tool_call_id": None, "metadata": None,
    }
    return {"status": "success", "result": {"output": output, "new_messages": [assistant],
                                          "history_replacement": None, "compactions": []}}


run_component(initialize, invoke)
