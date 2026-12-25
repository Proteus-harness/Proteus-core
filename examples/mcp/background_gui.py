#!/usr/bin/env python3
"""Expose private background-gui sessions over stdio MCP."""

import argparse
import base64
import contextlib
import json
import os
import re
import signal
import subprocess
import sys
import tempfile
from pathlib import Path


MAX_PNG_BYTES = 1024 * 1024
SESSION_PATTERN = r"[a-z0-9][a-z0-9-]{5,60}"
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


def tools_for_state_home(state_home, video=False, native=False):
    specs = TOOLS.copy()
    if video:
        import gui_video
        gui_video.register(specs, tool, native)
    if state_home is None:
        return specs
    tools = {}
    for name, spec in specs.items():
        schema = spec["inputSchema"]
        tools[name] = tool(spec["description"], {
            "session": {
                "type": "string", "minLength": 6, "maxLength": 61,
                "description": "ID returned by the Proteus background-gui helper when starting this task's private session.",
            },
            **schema["properties"],
        }, ("session", *schema["required"]))
    return tools


def arguments(name, schema, params):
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


def helper_call(helper, session, command, args, state_home):
    env = {**os.environ, "PYTHONIOENCODING": "utf-8"}
    if state_home is not None:
        env["XDG_STATE_HOME"] = str(state_home)
    process = subprocess.Popen(
        [sys.executable, "-B", str(helper), command, session, *args],
        stdout=subprocess.PIPE, stderr=subprocess.PIPE, encoding="utf-8", env=env,
    )
    try:
        stdout, stderr = process.communicate(timeout=12)
    except BaseException:
        # Settle only this synchronous helper, never a session/app it may own.
        process.kill()
        try:
            process.wait(timeout=2)
        except subprocess.TimeoutExpired:
            pass
        raise
    finally:
        process.stdout.close()
        process.stderr.close()
    if process.returncode:
        detail = (stdout.strip() or stderr.strip())[:512]
        raise ValueError(f"background-gui {command} failed: {detail}")
    return json.loads(stdout)


def text(value):
    return {"type": "text", "text": value}


def call_tool(helper, fixed_session, state_home, name, schema, params, clips=None):
    command, args = arguments(name, schema, params)
    session = fixed_session if state_home is None else params["session"]
    if not re.fullmatch(SESSION_PATTERN, session):
        raise ValueError("Invalid private background-gui session ID")
    if command == "record":
        if ("x" in params) != ("y" in params) or ("x" in params and "pixels" in params):
            raise ValueError("Record with either x and y for one click, pixels to scroll, or no input")
        action = None
        if "pixels" in params:
            def action():
                helper_call(helper, session, "scroll", [f"--vertical={params['pixels']}"], state_home)
        elif "x" in params:
            def action():
                helper_call(helper, session, "click", [str(params["x"]), str(params["y"])], state_home)
        return [text(json.dumps(clips.record(session, params, action)))]
    if command == "video_read":
        meta, images = clips.read(session, params)
        return [text(json.dumps(meta)), *images]
    if command != "screenshot":
        return [text(json.dumps(helper_call(helper, session, command, args, state_home), ensure_ascii=False))]

    with tempfile.TemporaryDirectory(prefix="proteus-bgui-") as directory:
        path = Path(directory) / "capture.png"
        result = helper_call(helper, session, command, [*args, "--path", str(path)], state_home)
        if not isinstance(result, dict):
            raise ValueError("background-gui did not return screenshot metadata")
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


def dispatch(request, helper, fixed_session, state_home, tools, clips=None):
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
        response["result"] = {"tools": [{"name": name, **spec} for name, spec in tools.items()]}
    elif method == "tools/call":
        name = params.get("name") if isinstance(params, dict) else None
        if not isinstance(name, str) or name not in tools:
            response["error"] = {"code": -32602, "message": "Unknown tool"}
        else:
            try:
                content = call_tool(helper, fixed_session, state_home, name, tools[name]["inputSchema"],
                                    params.get("arguments", {}), clips)
                response["result"] = {"content": content}
            except (OSError, ValueError, KeyError, subprocess.TimeoutExpired) as error:
                response["result"] = {"content": [text(str(error))], "isError": True}
    else:
        response["error"] = {"code": -32601, "message": "Unknown method"}
    return response


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("--helper", required=True, type=Path, help="Absolute path to background-gui's bgui.py")
    cli.add_argument("--state-home", type=Path,
                     help="Absolute dedicated XDG_STATE_HOME; require a private session ID on each call")
    mode = cli.add_mutually_exclusive_group()
    mode.add_argument("--video", action="store_true", help="Record and sample short private window videos")
    mode.add_argument("--native-video", action="store_true",
                      help="Also enable the client-side video_read protocol for GPT-6.3 Astra")
    args = cli.parse_args()
    if not args.helper.is_absolute() or not args.helper.is_file():
        cli.error("--helper must name an existing absolute path")
    session = None
    if args.state_home is not None:
        if not args.state_home.is_absolute():
            cli.error("--state-home must be absolute")
    else:
        session = os.environ.get("PROTEUS_BACKGROUND_GUI_SESSION", "")
        if not re.fullmatch(SESSION_PATTERN, session):
            cli.error("Set PROTEUS_BACKGROUND_GUI_SESSION to the private ID returned by bgui.py start")
    video = args.video or args.native_video
    tools = tools_for_state_home(args.state_home, video, args.native_video)
    with contextlib.ExitStack() as stack:
        clips = None
        if video:
            from gui_video import Clips
            root = stack.enter_context(tempfile.TemporaryDirectory(prefix="proteus-clips-"))
            clips = Clips(args.helper, args.state_home, root)
        serve(args, session, tools, clips)


def serve(args, session, tools, clips):
    # MCP and the Python helper both speak UTF-8 independently of the session locale.
    sys.stdin.reconfigure(encoding="utf-8", errors="strict")
    sys.stdout.reconfigure(encoding="utf-8", errors="strict")
    for line in sys.stdin:
        try:
            response = dispatch(json.loads(line), args.helper, session, args.state_home, tools, clips)
        except json.JSONDecodeError:
            response = {"jsonrpc": "2.0", "id": None, "error": {"code": -32700, "message": "Parse error"}}
        if response is not None:
            print(json.dumps(response, ensure_ascii=False, separators=(",", ":")), flush=True)


class _Terminated(BaseException):
    pass


def _terminate(_signum, _frame):
    raise _Terminated


if __name__ == "__main__":
    # Unwind the active helper wait so it can terminate and reap its child.
    # Then preserve the process's ordinary SIGTERM exit status.
    signal.signal(signal.SIGTERM, _terminate)
    try:
        main()
    except _Terminated:
        signal.signal(signal.SIGTERM, signal.SIG_DFL)
        signal.raise_signal(signal.SIGTERM)
