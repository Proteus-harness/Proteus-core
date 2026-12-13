"""An extra host-admitted family. No changes to the standard slot table."""
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[4] / "examples/modules"))
from component_runtime import ProtocolError, require_object, run_component

target = {"slot": "span", "module_id": "linear"}
generation = None


def initialize(params):
    global generation
    if params["protocol_version"] != "proteus.component/v1" or len(params["exports"]) != 1:
        raise ProtocolError("unexpected span initialization")
    export, = params["exports"]
    expected = {**target, "contract_version": "v1", "composition": "select_one"}
    if any(export.get(key) != value for key, value in expected.items()) or export["host_features"]:
        raise ProtocolError("unexpected span authority")
    generation = require_object(export["module_config"], {"generation"}, "config")["generation"]
    return {
        "protocol_version": "proteus.component/v1", "component_id": params["component_id"],
        "exports": [{**expected, "module_features": [], "config_schema": None}],
    }


def invoke(context, method, values):
    if context.export != target or method != "span.measure" or not values:
        raise ProtocolError("unexpected span request")
    with Path("span-calls").open("a", encoding="utf-8") as trace:
        trace.write(generation + "\n")
    return [min(values), max(values)]


run_component(initialize, invoke)
