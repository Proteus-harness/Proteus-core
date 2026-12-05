#!/usr/bin/env python3
"""Expose an operator-selected background-gui session over stdio MCP."""

import argparse
import base64
import json
import os
import re
import subprocess
import sys
import tempfile
from pathlib import Path


MAX_PNG_BYTES = 1024 * 1024
COORDINATE = {"type": "integer", "minimum": 0, "maximum": 8191}
POINT = {"x": COORDINATE, "y": COORDINATE}
WINDOW = {"window": {"type": "integer", "minimum": 1, "maximum": 2**64 - 1}}


def tool(description, properties=None, required=()):
    return {
        "description": description,
        "inputSchema": {
            "type": "object", "properties": properties or {},
            "required": list(required), "additionalProperties": False,
        },
    }


TOOLS = {
    "windows": tool("List windows in the private background-gui session."),
    "screenshot": tool(
        "Observe the private output or one window. Use a whole-output screenshot for click coordinates.",
        WINDOW,
    ),
    "focus": tool("Focus a window listed by windows, only in the private session.", WINDOW, ("window",)),
    "click": tool("Click using pixels from a fresh whole-output screenshot.", POINT, ("x", "y")),
    "move": tool("Move the private pointer using whole-output pixels.", POINT, ("x", "y")),
    "scroll": tool("Scroll vertically at the private pointer; positive pixels scroll down.", {
        "pixels": {"type": "integer", "minimum": -10000, "maximum": 10000},
    }, ("pixels",)),
    "press_key": tool("Send one XKB key or chord (e.g. Return or ctrl+a) to the focused private window.", {
        "key": {"type": "string", "minLength": 1, "maxLength": 80},
    }, ("key",)),
    "type_text": tool("Type literal text into the focused private window.", {
        "text": {"type": "string", "minLength": 1, "maxLength": 4096},
    }, ("text",)),
}


def arguments(name, params):
    schema = TOOLS[name]["inputSchema"]
    props = schema["properties"]
    if not isinstance(params, dict) or params.keys() - props.keys() or not set(schema["required"]) <= params.keys():
        raise ValueError("Missing or unexpected tool arguments")
    for key, value in params.items():
        spec = props[key]
        if spec["type"] == "integer":
            valid = type(value) is int and spec["minimum"] <= value <= spec["maximum"]
        else:
            valid = (isinstance(value, str) and "\0" not in value
                     and spec["minLength"] <= len(value) <= spec["maxLength"])
        if not valid:
            raise ValueError(f"Invalid argument: {key}")
    if name in ("click", "move"):
        return name, [str(params["x"]), str(params["y"])]
    if name == "focus":
        return name, [str(params["window"])]
    if name == "screenshot" and "window" in params:
        return name, ["--window", str(params["window"])]
    if name == "scroll":
        return name, [f"--vertical={params['pixels']}"]
    if name == "press_key":
        return "key", ["--", params["key"]]
    if name == "type_text":
        return "type", ["--", params["text"]]
    return name, []


def helper_call(helper, session, command, args):
    process = subprocess.run(
        [sys.executable, "-B", str(helper), command, session, *args],
        capture_output=True, text=True, timeout=12, check=False,
    )
    if process.returncode:
        detail = (process.stdout.strip() or process.stderr.strip())[:512]
        raise ValueError(f"background-gui {command} failed: {detail}")
    return json.loads(process.stdout)


def text(value):
    return {"type": "text", "text": value}


def call_tool(helper, session, name, params):
    command, args = arguments(name, params)
    if command != "screenshot":
        return [text(json.dumps(helper_call(helper, session, command, args), ensure_ascii=False))]

    with tempfile.TemporaryDirectory(prefix="proteus-bgui-") as directory:
        path = Path(directory) / "capture.png"
        result = helper_call(helper, session, command, [*args, "--path", str(path)])
        with path.open("rb") as file:
            png = file.read(MAX_PNG_BYTES + 1)
        if len(png) > MAX_PNG_BYTES:
            raise ValueError("Screenshot exceeds 1 MiB; capture a smaller window or use a smaller private output")
        if not png.startswith(b"\x89PNG\r\n\x1a\n"):
            raise ValueError("background-gui did not return a PNG")
        size = f"{result['width']}x{result['height']} ({result['coordinate_space']} pixels)"
        return [text(size), {
            "type": "image", "mimeType": "image/png",
            "data": base64.b64encode(png).decode("ascii"),
        }]


def dispatch(request, helper, session):
    if not isinstance(request, dict) or "id" not in request:
        return None
    method, params = request.get("method"), request.get("params", {})
    response = {"jsonrpc": "2.0", "id": request["id"]}
    if method == "initialize":
        response["result"] = {
            "protocolVersion": "2025-11-25", "capabilities": {"tools": {}},
            "serverInfo": {"name": "proteus-background-gui", "version": "0.1.0"},
        }
    elif method == "ping":
        response["result"] = {}
    elif method == "tools/list":
        response["result"] = {"tools": [{"name": name, **spec} for name, spec in TOOLS.items()]}
    elif method == "tools/call":
        name = params.get("name") if isinstance(params, dict) else None
        if not isinstance(name, str) or name not in TOOLS:
            response["error"] = {"code": -32602, "message": "Unknown tool"}
        else:
            try:
                content = call_tool(helper, session, name, params.get("arguments", {}))
                response["result"] = {"content": content}
            except (OSError, ValueError, KeyError, subprocess.TimeoutExpired) as error:
                response["result"] = {"content": [text(str(error))], "isError": True}
    else:
        response["error"] = {"code": -32601, "message": "Unknown method"}
    return response


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("--helper", required=True, type=Path, help="Absolute path to background-gui's bgui.py")
    args = cli.parse_args()
    if not args.helper.is_absolute() or not args.helper.is_file():
        cli.error("--helper must name an existing absolute path")
    session = os.environ.get("PROTEUS_BACKGROUND_GUI_SESSION", "")
    if not re.fullmatch(r"[a-z0-9][a-z0-9-]{5,60}", session):
        cli.error("Set PROTEUS_BACKGROUND_GUI_SESSION to the private ID returned by bgui.py start")
    for line in sys.stdin:
        try:
            response = dispatch(json.loads(line), args.helper, session)
        except json.JSONDecodeError:
            response = {"jsonrpc": "2.0", "id": None, "error": {"code": -32700, "message": "Parse error"}}
        if response is not None:
            print(json.dumps(response, ensure_ascii=False, separators=(",", ":")), flush=True)


if __name__ == "__main__":
    main()
