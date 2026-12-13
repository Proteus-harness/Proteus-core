"""External observer fixture with independent audit and metrics projections."""
import json
import sys
import time
import uuid
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[4] / "examples/modules"))
from component_runtime import ProtocolError, require_object, run_component

mode, destination = sys.argv[1:]
export_ref = {"slot": "domain_observer", "module_id": mode}


def initialize(params):
    if params["protocol_version"] != "proteus.component/v1" or len(params["exports"]) != 1:
        raise ProtocolError("unexpected observer component shape")
    export = params["exports"][0]
    expected = {**export_ref, "contract_version": "v1", "composition": "ordered_many"}
    if any(export.get(key) != value for key, value in expected.items()) or export["host_features"]:
        raise ProtocolError("unexpected observer authority")
    if mode == "unused":
        with open(destination, "a", encoding="utf-8") as output:
            output.write(json.dumps(["unused component launched"]) + "\n")
    return {
        "protocol_version": "proteus.component/v1",
        "component_id": params["component_id"],
        "exports": [{**expected, "module_features": [], "config_schema": None}],
    }


def invoke(context, method, params):
    if context.export != export_ref or method != "observe":
        raise ProtocolError("unexpected invocation target")
    require_object(params, {"point", "payload"}, "observation")
    if mode == "report":
        if params["point"] != {"owner": "execution_report", "name": "published", "version": 1}:
            raise ProtocolError("unexpected report point")
        payload = require_object(params["payload"], {"report_id", "count"}, "published")
        uuid.UUID(payload["report_id"])
        with open(destination, "a", encoding="utf-8") as output:
            output.write(json.dumps([mode, payload["report_id"], payload["count"]]) + "\n")
        return {}
    if mode in {"visible", "hidden"}:
        if params["point"] != {"owner": "presentation", "name": "ready_counts", "version": 2}:
            raise ProtocolError("unexpected presentation point")
        payload = require_object(params["payload"], {"visible", "hidden"}, "ready counts")
        with open(destination, "a", encoding="utf-8") as output:
            output.write(json.dumps([mode, payload[mode]]) + "\n")
        return {}
    if mode == "admission":
        if params["point"] != {"owner": "aggregate", "name": "admitted", "version": 1}:
            raise ProtocolError("unexpected admission point")
        payload = require_object(params["payload"], {"execution_id", "count"}, "admission")
        uuid.UUID(payload["execution_id"])
        with open(destination, "a", encoding="utf-8") as output:
            output.write(json.dumps([mode, payload["execution_id"], payload["count"]]) + "\n")
        return {}
    if params["point"] != {"owner": "aggregate", "name": "completed", "version": 1}:
        raise ProtocolError("unknown observation point")
    payload = require_object(params["payload"], {"execution_id", "result"}, "completion")
    uuid.UUID(payload["execution_id"])
    result = require_object(payload["result"], {"count", "sum", "min", "max"}, "aggregate")
    if mode == "metrics":
        projected = {"count": result["count"], "range": result["max"] - result["min"]}
    else:
        projected = params["point"]
    with open(destination, "a", encoding="utf-8") as output:
        output.write(json.dumps([mode, payload["execution_id"], projected]) + "\n")
    if mode == "slow":
        while not context.is_cancelled():
            time.sleep(0.01)
        context.ensure_active()
    if mode == "invalid":
        return {"replacement": 9000}
    return {}


run_component(initialize, invoke)
