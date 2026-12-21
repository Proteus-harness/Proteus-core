#!/usr/bin/env python3
"""Dependency-free search tool and context provider example for Proteus.

The module speaks JSON-RPC 2.0 as one compact JSON object per stdout line and
uses ripgrep only as its search engine. Python is an example implementation
language, not part of the protocol.
"""

from __future__ import annotations

import base64
import json
import signal
import subprocess
import sys
import threading
from pathlib import Path, PurePath
from typing import Any

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from component_runtime import (
    require_initialize, require_initialize_export, require_features,  # noqa: E402
    advertised_export, component_manifest,
    InvocationCanceled,
    InvocationContext,
    ProtocolError,
    require_object,
    run_component,
)
from search_contract import normalize_prefix, search_tool_result  # noqa: E402

MODULE_ID = "python_rg"
CONTRACTS = {"tool": "v1", "context_provider": "v1"}
active_exports: list[dict[str, Any]] = []

QUERY_FIELDS = {
    "text",
    "cwd",
    "max_results",
    "use_case",
    "starts_with",
    "ends_with",
}

active_rg: set[subprocess.Popen[str]] = set()
active_rg_lock = threading.Lock()
shutting_down = False


def require_string_list(value: Any, label: str) -> list[str]:
    if not isinstance(value, list) or any(not isinstance(item, str) for item in value):
        raise ProtocolError(f"{label} must be an array of strings")
    return value


def validate_initialize(params: Any) -> str:
    global active_exports
    params = require_initialize(params)
    component_id = params["component_id"]
    exports = params["exports"]
    if not isinstance(exports, list) or not exports:
        raise ProtocolError("python search component requires explicit exports")
    admitted = []
    for value in exports:
        export = require_initialize_export(value)
        slot = export["slot"]
        if (slot not in CONTRACTS or export["module_id"] != MODULE_ID
                or export["contract_version"] != CONTRACTS[slot]
                or export["composition"] != "ordered_many"):
            raise ProtocolError(f"unsupported initialize export: {export!r}")
        if any(entry["slot"] == slot for entry in admitted):
            raise ProtocolError(f"duplicate export: {slot}")
        if not isinstance(export["module_config"], dict):
            raise ProtocolError("initialize module_config must be an object")
        require_features(export["host_features"])
        admitted.append(advertised_export(export))
    active_exports = admitted
    return component_id


def validate_query(params: Any) -> dict[str, Any]:
    query = require_object(params, QUERY_FIELDS, "SearchQuery")
    if not isinstance(query["text"], str):
        raise ProtocolError("SearchQuery.text must be a string")
    if not isinstance(query["cwd"], str):
        raise ProtocolError("SearchQuery.cwd must be a string")
    if (
        not isinstance(query["max_results"], int)
        or isinstance(query["max_results"], bool)
        or query["max_results"] < 0
    ):
        raise ProtocolError("SearchQuery.max_results must be a non-negative integer")
    if query["use_case"] is not None and not isinstance(query["use_case"], str):
        raise ProtocolError("SearchQuery.use_case must be a string or null")
    query["starts_with"] = require_string_list(
        query["starts_with"], "SearchQuery.starts_with"
    )
    query["ends_with"] = require_string_list(
        query["ends_with"], "SearchQuery.ends_with"
    )
    return query


def safe_search_roots(prefixes: list[str], cwd: str) -> list[str]:
    roots: list[str] = []
    for prefix in prefixes:
        trimmed = normalize_prefix(prefix).rstrip("/")
        if not trimmed or trimmed == ".":
            roots.append(".")
            continue
        path = PurePath(trimmed)
        if path.is_absolute() or ".." in path.parts:
            continue
        # A literal prefix can include several siblings and need not exist.
        # Only a trailing slash allows narrowing directly to that directory.
        root = path if prefix.endswith("/") else path.parent
        while root != PurePath(".") and not (Path(cwd) / root).is_dir():
            root = root.parent
        roots.append(str(root))
    if not roots or "." in roots:
        return ["."]
    unique_roots = sorted(set(roots))
    return [
        root for root in unique_roots
        if not any(PurePath(parent) in PurePath(root).parents for parent in unique_roots)
    ]


def path_matches(path: str, starts_with: list[str], ends_with: list[str]) -> bool:
    starts = not starts_with or any(path.startswith(normalize_prefix(prefix)) for prefix in starts_with)
    ends = not ends_with or any(path.endswith(suffix) for suffix in ends_with)
    return starts and ends


def rg_text(value: Any, label: str) -> str | None:
    if isinstance(value, dict):
        if isinstance(value.get("text"), str):
            return value["text"]
        if set(value) == {"bytes"} and isinstance(value["bytes"], str):
            try:
                decoded = base64.b64decode(value["bytes"], validate=True)
            except ValueError as error:
                raise RuntimeError(f"ripgrep returned malformed byte {label}") from error
            try:
                return decoded.decode("utf-8")
            except UnicodeDecodeError:
                return None
    raise RuntimeError(f"ripgrep returned non-text {label}")


def stop_process(process: subprocess.Popen[str]) -> None:
    if process.poll() is None:
        process.terminate()
        try:
            process.wait(timeout=0.5)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait()
    with active_rg_lock:
        active_rg.discard(process)


def search_with_omissions(
    query: dict[str, Any], context: InvocationContext,
) -> tuple[list[dict[str, Any]], int]:
    text = query["text"]
    max_results = query["max_results"]
    if not text.strip() or max_results == 0:
        return [], 0

    command = [
        "rg",
        "--json",
        "--max-columns",
        "2000",
        "--max-filesize",
        "1M",
        "--",
        text,
        *safe_search_roots(query["starts_with"], query["cwd"]),
    ]
    chunks: list[dict[str, Any]] = []
    unrepresentable = 0

    def finish() -> tuple[list[dict[str, Any]], int]:
        if unrepresentable:
            detail = omission_summary(unrepresentable)
            if not chunks:
                raise RuntimeError(detail)
            print(detail, file=sys.stderr)
        return chunks, unrepresentable

    # EOF can race an invocation already admitted by the wire runtime.
    # A child is either registered before shutdown or never started.
    with active_rg_lock:
        if shutting_down:
            raise InvocationCanceled("search process is shutting down")
        process = subprocess.Popen(
            command,
            cwd=query["cwd"],
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            text=True,
            encoding="utf-8",
            errors="replace",
        )
        active_rg.add(process)
    assert process.stdout is not None
    try:
        context.on_cancel(lambda: stop_process(process))
        for line in process.stdout:
            context.ensure_active()
            event = json.loads(line)
            if event.get("type") != "match":
                continue
            data = event.get("data")
            if not isinstance(data, dict):
                raise RuntimeError("ripgrep match event has no data object")
            path = rg_text(data.get("path"), "path")
            if path is None:
                unrepresentable += 1
                continue
            path = path.removeprefix("./")
            if not path_matches(path, query["starts_with"], query["ends_with"]):
                continue
            line_number = data.get("line_number")
            if not isinstance(line_number, int):
                raise RuntimeError("ripgrep match event has no integer line_number")
            content = rg_text(data.get("lines"), "lines")
            if content is None:
                unrepresentable += 1
                continue
            chunks.append(
                {
                    "source": f"process:{MODULE_ID}",
                    "path": path,
                    "content": content.rstrip("\r\n"),
                    "render_mode": "source_annotated",
                    "score": None,
                    "metadata": {"line": line_number, "module_id": MODULE_ID},
                }
            )
            if len(chunks) >= max_results:
                return finish()
        status = process.wait()
        context.ensure_active()
        if status not in (0, 1):
            raise RuntimeError(f"ripgrep exited with status {status}")
        return finish()
    finally:
        # The search owns its read end; cancellation only stops the child.
        try:
            stop_process(process)
        finally:
            process.stdout.close()


def omission_summary(count: int) -> str:
    return f"ripgrep omitted {count} matching row(s) with non-UTF-8 paths or text"


def search(query: dict[str, Any], context: InvocationContext) -> list[dict[str, Any]]:
    return search_with_omissions(query, context)[0]


def initialize(params: Any) -> dict[str, Any]:
    component_id = validate_initialize(params)
    return component_manifest(component_id, active_exports)


def invoke(context: InvocationContext, method: str, params: Any) -> dict[str, Any]:
    slot = context.export.get("slot")
    if not any(context.export == {"slot": entry["slot"], "module_id": MODULE_ID}
               for entry in active_exports):
        raise ProtocolError(f"unknown component export: {context.export!r}")
    if slot == "context_provider":
        if method == "catalog":
            return {"result": None}
        if method != "provide":
            raise ProtocolError(f"unknown provider method: {method}")
        request = require_object(params, {"input", "attribution", "skills"}, "provider request")
        require_object(request["attribution"], {"execution_id", "agent"}, "attribution")
        source = require_object(request["input"], {"provider_id", "task", "metadata"}, "provider input")
        if source["provider_id"] != MODULE_ID:
            raise ProtocolError("provider_id must select python_rg")
        return {"result": search(validate_query(source["metadata"]), context)}
    if method == "list":
        return {"result": [{"spec": {
            "name": "search", "description": "Search workspace text with ripgrep",
            "input_schema": {"type": "object", "properties": {
                "query": {"type": "string"}, "max_results": {"type": "integer", "minimum": 0},
                "use_case": {"type": "string"},
                "starts_with": {"type": "array", "items": {"type": "string"}},
                "ends_with": {"type": "array", "items": {"type": "string"}},
            }, "required": ["query"]},
            "surface": {"kind": "function", "strict": False, "output_schema": None},
            "safety": "ReadOnly", "supports_parallel_tool_calls": True,
            "timeout_ms": 60000, "metadata": {"hot": True, "category": "search"},
        }, "model_visible": True, "user_command": None}]}
    if method != "invoke":
        raise ProtocolError(f"unknown tool method: {method}")
    request = require_object(params, {"call", "cwd", "attribution", "skills"}, "tool request")
    require_object(request["attribution"], {"execution_id", "agent"}, "attribution")
    call = require_object(request["call"], {"id", "name", "args", "surface", "raw_arguments"}, "ToolCall")
    if call["name"] != "search" or call["surface"] != "function" or not isinstance(call["args"], dict):
        raise ProtocolError("expected search function call")
    args = call["args"]
    query = validate_query({"text": args.get("query"), "cwd": request["cwd"],
                            "max_results": args.get("max_results", 20), "use_case": args.get("use_case"),
                            "starts_with": args.get("starts_with", []), "ends_with": args.get("ends_with", [])})
    chunks, omitted = search_with_omissions(query, context)
    reply = search_tool_result(call["id"], chunks)
    if omitted:
        reply["result"]["metadata"]["omitted_non_utf8"] = omitted
        reply["result"]["output"] += "\n" + omission_summary(omitted)
    return reply


def terminate_from_signal(_signum: int, _frame: Any) -> None:
    if not shutting_down:
        raise SystemExit(143)


def main() -> int:
    global shutting_down
    signal.signal(signal.SIGTERM, terminate_from_signal)
    signal.signal(signal.SIGINT, terminate_from_signal)
    try:
        run_component(initialize, invoke)
    finally:
        with active_rg_lock:
            shutting_down = True
            processes = list(active_rg)
        for process in processes:
            stop_process(process)


if __name__ == "__main__":
    raise SystemExit(main())
