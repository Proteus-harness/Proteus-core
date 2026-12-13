"""Inert policy/v1 for the explicit batch IPC timing probe; no artificial waits."""
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "modules"))
from component_runtime import ProtocolError, run_component


def initialize(params):
    exports = []
    for export in params["exports"]:
        if (export["slot"], export["module_id"], export["contract_version"]) != (
            "policy", "perf.policy", "v1"
        ):
            raise ProtocolError("unexpected timing policy binding")
        exports.append({key: export[key] for key in (
            "slot", "module_id", "contract_version", "composition"
        )} | {"module_features": [], "config_schema": None})
    return {"protocol_version": "proteus.component/v1", "component_id": params["component_id"], "exports": exports}


def invoke(context, method, params):
    context.ensure_active()
    if method not in ("evaluate", "evaluate_visibility"):
        raise ProtocolError("unexpected timing policy method")
    return {"result": "Allow"}


run_component(initialize, invoke)
