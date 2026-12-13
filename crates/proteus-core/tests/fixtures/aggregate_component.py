"""A callback-free aggregate worker with deterministic generation barriers."""
import json
import sys
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[4] / "examples/modules"))
from component_runtime import ProtocolError, require_object, run_component

root = Path(sys.argv[1])
export_ref = {"slot": "aggregate", "module_id": "numbers"}
version = None


def initialize(params):
    global version
    if params["protocol_version"] != "proteus.component/v1" or len(params["exports"]) != 1:
        raise ProtocolError("unexpected worker shape")
    export = params["exports"][0]
    expected = {**export_ref, "contract_version": "v1", "composition": "select_one"}
    if any(export.get(key) != value for key, value in expected.items()) or export["host_features"]:
        raise ProtocolError("unexpected aggregate authority")
    version = require_object(export["module_config"], {"version"}, "worker config")["version"]
    (root / f"started-{version}").touch()
    if version == "broken":
        raise ProtocolError("synthetic replacement refuses startup")
    return {
        "protocol_version": "proteus.component/v1",
        "component_id": params["component_id"],
        "exports": [{**expected, "module_features": [], "config_schema": None}],
    }


def invoke(context, method, params):
    if context.export != export_ref or method != "aggregate.calculate":
        raise ProtocolError("unexpected target")
    values = require_object(params, {"values"}, "batch")["values"]
    with (root / "calls").open("a", encoding="utf-8") as out:
        out.write(json.dumps([version, values]) + "\n")
    if version == "refuse":
        raise ProtocolError("synthetic rejected calculation")
    if version == "A":
        result = {"count": len(values), "sum": sum(values), "min": min(values), "max": max(values)}
        if values == [41]:
            (root / "waiting-for-A").touch()
            while not (root / "deliver-A").exists():
                context.ensure_active()
                time.sleep(0.01)
        return result
    ordered = sorted(values)
    return {"count": len(ordered), "sum": sum(ordered), "min": ordered[0], "max": ordered[-1]}


run_component(initialize, invoke)
