"""Shared protocol surface of the three select-one Workflow test processes."""
import uuid

from component_runtime import ProtocolError


def initialize(params):
    exports = []
    for export in params["exports"]:
        if (export["slot"], export["contract_version"], export["composition"]) != ("workflow", "v1", "select_one"):
            raise ProtocolError("expected workflow/v1")
        exports.append({key: export[key] for key in ("slot", "module_id", "contract_version", "composition")}
                       | {"module_features": [], "config_schema": None})
    return {"protocol_version": "proteus.component/v1", "component_id": params["component_id"], "exports": exports}


def assistant(text):
    return {"id": str(uuid.uuid4()), "role": "Assistant", "phase": None,
            "parts": [{"part_id": str(uuid.uuid4()), "provenance": "model", "scope": "conversation", "payload": {"Text": {"text": text}}}],
            "name": None, "tool_call_id": None, "metadata": None}
