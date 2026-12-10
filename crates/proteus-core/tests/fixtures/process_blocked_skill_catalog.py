"""Inert context-provider/v4 catalogue gate for the addons snapshot lifetime test."""

import sys
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[4] / "examples/modules"))
from component_runtime import PROTOCOL_VERSION, ProtocolError, run_component

marker = release = None


def initialize(params):
    global marker, release
    [export] = params["exports"]
    identity_fields = ("slot", "module_id", "contract_version", "composition")
    if params["protocol_version"] != PROTOCOL_VERSION or tuple(
        export[key] for key in identity_fields
    ) != ("context_provider", "skills-fixture", "v4", "ordered_many"):
        raise ProtocolError("unexpected catalogue fixture export")
    marker = Path(export["module_config"]["marker"])
    release = Path(export["module_config"]["release"])
    return {
        "protocol_version": PROTOCOL_VERSION,
        "component_id": params["component_id"],
        "exports": [{
            **{key: export[key] for key in identity_fields},
            "module_features": [],
            "config_schema": None,
        }],
    }


def invoke(context, method, params):
    if method != "catalog" or params["skills"]["disabled"] != ["old-skill"]:
        raise ProtocolError("only the old inert catalogue is valid")
    marker.write_text("started")
    deadline = time.monotonic() + 30
    while not release.exists():
        context.ensure_active()
        if time.monotonic() >= deadline:
            raise ProtocolError("catalogue fixture release timed out")
        time.sleep(0.01)
    return {"result": {"skills": [{
        "id": "old-skill",
        "name": "Old skill",
        "description": "Inert test descriptor",
        "path": str(Path(params["cwd"]) / "old-skill.md"),
        "source": "fixture",
        "enabled": True,
    }], "warnings": []}}


if __name__ == "__main__":
    run_component(initialize, invoke)
