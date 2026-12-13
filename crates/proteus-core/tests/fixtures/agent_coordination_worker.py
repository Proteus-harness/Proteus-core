"""Shared transport for independent scheduling fixture packages."""

import json
import sys
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[4] / "examples/modules"))
from component_runtime import ProtocolError, require_object, run_component


def run_scheduler(module_id, schedule):
    destination = Path(sys.argv[1])
    target = {"slot": "agent_coordination", "module_id": module_id}
    identity = {**target, "contract_version": "v1", "composition": "select_one"}

    def initialize(params):
        exports = params.get("exports", [])
        if len(exports) != 1 or any(exports[0].get(key) != value for key, value in identity.items()):
            raise ProtocolError("unexpected coordinator authority")
        if exports[0]["host_features"]:
            raise ProtocolError("coordinator must not have host features")
        return {
            "protocol_version": "proteus.component/v1",
            "component_id": params["component_id"],
            "exports": [{**identity, "module_features": [], "config_schema": None}],
        }

    def invoke(context, method, params):
        if context.export != target or method != "schedule_tasks":
            raise ProtocolError("unexpected coordinator method")
        request = require_object(params, {"count"}, "eligible batch")
        count = request["count"]
        if type(count) is not int or not 2 <= count <= 64:
            raise ProtocolError("bad eligible count")
        with destination.open("a", encoding="utf-8") as output:
            output.write(json.dumps([module_id, request]) + "\n")
        return schedule(count, context)

    run_component(initialize, invoke)


if __name__ == "__main__":
    def slow(_count, context):
        while not context.is_cancelled():
            time.sleep(0.01)
        context.ensure_active()
    run_scheduler("slow", slow)
