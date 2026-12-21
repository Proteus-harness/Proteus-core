"""Non-Rust model/v1 boundary fixture; all test behavior is export-configured."""
import os
import hashlib
import json
import uuid
import sys
import threading
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[4] / "examples/modules"))
from component_runtime import HostError, ProtocolError, run_component

settings = {}


def initialize(params):
    if params["protocol_version"] != "proteus.component/v1":
        raise ProtocolError("expected component v1")
    exports = []
    for export in params["exports"]:
        if (export["slot"], export["contract_version"], export["composition"]) != ("model", "v1", "select_one"):
            raise ProtocolError("expected model/v1 select_one")
        settings[export["module_id"]] = export["module_config"]
        if "pid_marker" in export["module_config"]:
            with Path(export["module_config"]["pid_marker"]).open("a") as file:
                file.write(str(os.getpid()) + "\n")
        if gate := export["module_config"].get("test_restart_gate"):
            first = Path(gate["first"])
            if first.exists():
                Path(gate["ready"]).touch()
                deadline = time.monotonic() + 8
                while not Path(gate["release"]).exists():
                    if time.monotonic() >= deadline:
                        raise RuntimeError("test restart gate was not released")
                    time.sleep(0.005)
            else:
                first.touch()
        exports.append({key: export[key] for key in ("slot", "module_id", "contract_version", "composition")})
        exports[-1]["module_features"] = [feature for feature in export["host_features"]
                                        if feature in export["module_config"].get("features", ["model.catalog.v1", "model.quota.v1"])]
        exports[-1]["config_schema"] = None
    return {"protocol_version": "proteus.component/v1", "component_id": params["component_id"], "exports": exports}


def invoke(context, method, params):
    config = settings[context.export["module_id"]]
    if method in config.get("metadata_errors", {}):
        raise ProtocolError(config["metadata_errors"][method])
    if method == "describe":
        if not isinstance(params, dict) or set(params) != {"model"} or set(params["model"]) != {"provider", "model"}:
            raise ProtocolError("describe expects a ModelRef")
        name = params["model"]["model"]
        if config.get("describe_from_catalog"):
            models = json.loads(Path(config["catalog_path"]).read_text())["models"]
            if not any(model["id"] == name for model in models):
                raise ProtocolError(f"unsupported model {name}")
        if "descriptors" in config:
            if name not in config["descriptors"]:
                raise ProtocolError(f"unsupported model {name}")
            return config["descriptors"][name]
        return config["descriptor"]
    if method == "catalog":
        if params is not None:
            raise ProtocolError("catalog expects null")
        if config.get("catalog_wait"):
            Path(config["catalog_marker"]).write_text("started")
            while not Path(config["catalog_release"]).exists():
                context.ensure_active()
                time.sleep(0.005)
        if "catalog_path" in config:
            return json.loads(Path(config["catalog_path"]).read_text())
        return config.get("catalog")
    if method == "estimate_input":
        if config.get("expected_estimate_input") != params:
            raise ProtocolError("estimate input changed")
        if config.get("estimate_wait"):
            marker = Path(config["estimate_marker"])
            marker.write_text("started")
            context.on_cancel(lambda: marker.write_text("canceled"))
            while not context.is_cancelled():
                time.sleep(0.005)
            context.ensure_active()
        return config.get("input_estimate")
    if method == "quota":
        if params is not None:
            raise ProtocolError("quota expects null")
        if config.get("quota_wait"):
            marker = Path(config["quota_marker"])
            marker.write_text("started")
            context.on_cancel(lambda: marker.write_text("canceled"))
            while not context.is_cancelled():
                time.sleep(0.005)
            context.ensure_active()
        return config.get("quota")
    if method != "stream" or set(params) != {"request", "stream"}:
        raise ProtocolError("invalid model request")
    if "expected_input" in config and params != config["expected_input"]:
        raise ProtocolError("canonical model input changed")
    expected = config.get("expected_inputs", {}).get(params["request"]["model"]["model"])
    if expected is not None and params != expected:
        raise ProtocolError("per-model canonical shaping changed")
    mode = config.get("mode", "normal")
    if mode == "image_probe":
        images = [part["payload"]["Image"]["image"] for message in params["request"]["messages"]
                  for part in message["parts"] if "Image" in part["payload"]]
        for image in images:
            if hashlib.sha256(Path(image["path"]).read_bytes()).hexdigest() != image["id"]:
                raise ProtocolError("image content changed")
        response = json.loads(json.dumps(config["terminal"]["response"]))
        response["messages"][0]["id"] = str(uuid.uuid4())
        response["messages"][0]["parts"][0]["part_id"] = str(uuid.uuid4())
        response["messages"][0]["parts"][0]["payload"]["Text"]["text"] = f"Images received: {len(images)}"
        if "capture_path" in config:
            with Path(config["capture_path"]).open("a") as file:
                file.write(json.dumps(params["request"]) + "\n")
        return {"event_count": 0, "terminal": {"kind": "response", "response": response}}
    marker = Path(config["marker"]) if "marker" in config else None
    marker_lock = threading.Lock()
    marker_terminal = False

    def mark(value, terminal=False):
        nonlocal marker_terminal
        if not marker:
            return
        with marker_lock:
            if marker_terminal:
                return
            marker_terminal = terminal
            pending = marker.with_suffix(".pending")
            pending.write_text(value)
            pending.replace(marker)

    if marker:
        mark("started")
        context.on_cancel(lambda: mark("canceled", terminal=True))
    if mode == "crash":
        os._exit(23)
    if mode == "forbidden":
        context.host_call("host.workflow.execute_tool", {})
    events = config.get("events", [])
    repeat = config.get("repeat", 1)
    count = 0
    for _ in range(repeat):
        for event in events:
            sequence = count + (1 if mode == "bad_sequence" else 0)
            try:
                context.host_call("host.model.emit", {"sequence": sequence, "event": event})
            except HostError:
                if mode != "bad_sequence":
                    mark("consumer_closed", terminal=True)
                    raise
                break  # deliberately ignore rejection: host must still fail the stream
            count += 1
            mark(str(count))
    if mode == "wait":
        while not context.is_cancelled():
            time.sleep(0.005)
        context.ensure_active()
    terminal = config["terminal"]
    if config.get("fresh_response_ids") and terminal["kind"] == "response":
        terminal = json.loads(json.dumps(terminal))
        for message in terminal["response"]["messages"]:
            message["id"] = str(uuid.uuid4())
            for part in message["parts"]:
                part["part_id"] = str(uuid.uuid4())
    if mode == "bad_count":
        count += 1
    return {"event_count": count, "terminal": terminal}


run_component(initialize, invoke)
