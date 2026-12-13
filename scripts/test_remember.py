#!/usr/bin/env python3
"""Live /remember + typed remember parity on HTTP and stdio, with no model."""
import argparse
import asyncio
import http.client
import json
import os
from pathlib import Path
import secrets
import sqlite3
from contextlib import closing
import sys
import tempfile
from urllib.parse import urlencode, urlsplit

PROBE = Path(__file__).resolve().parents[1] / "crates/proteus-core/tests/fixtures/process_phase8_memory.py"


def write_profile(path, modules, memory, mode="normal"):
    def component(package, slot, name):
        binary = (modules / f"proteus-{package}-module").resolve(strict=True)
        return {"command": str(binary), "exports": {slot: {name: {}}}}

    components = {
        "storage": component("session-storage", "session_storage", "conversation"),
        "policy": component("policy-pack", "policy", "allow_all"),
    }
    tool_config = {}
    if memory == "jsonl":
        components["memory"] = component("memory-pack", "tool", "jsonl_memory")
        tool_config["jsonl_memory"] = {"path": str(path.parent / "memory.jsonl")}
    elif memory == "probe":
        components["phase8-memory-component"] = {
            "command": sys.executable, "args": ["-B", str(PROBE)],
            "exports": {"tool": {"phase8-memory": {}}},
        }
        tool_config["phase8-memory"] = {"record_path": str(path.parent / "probe.jsonl")}
    config = {
        "active_provider": None, "providers": {}, "agent_control": {"surface": "none", "roles": []},
        "modules": {"session_storage": "conversation", "policy": "allow_all"},
        "permissions": {"mode": mode},
        "tools": {"enabled": ["remember_fact"] if memory else []},
        "components": components,
        "module_config": {"tool": tool_config},
    }
    replacement = path.with_suffix(".next")
    replacement.write_text(json.dumps(config), encoding="utf-8")
    replacement.replace(path)


def submit_http(address, token, route, request=None):
    connection = http.client.HTTPConnection(address.hostname, address.port, timeout=10)
    try:
        connection.request(
            "POST" if request else "GET", route, json.dumps(request) if request else None,
            {"Authorization": f"Bearer {token}", "Content-Type": "application/json"},
        )
        response = connection.getresponse()
        assert response.status == 200, (route, response.status)
        return json.load(response)
    finally:
        connection.close()


async def connect(child, token):
    # HTTP addresses a session explicitly. Stdio uses its current session and
    # interleaves event notifications with the numbered command responses.
    route = address = None
    if token:
        ready = json.loads(await child.stdout.readline())
        address = urlsplit(ready["origin"])
        assert ready["type"] == "http_ready" and address.hostname == "127.0.0.1"
        bootstrap = await asyncio.to_thread(submit_http, address, token, "/bootstrap")
        session = bootstrap["session_dir"]
        route = "/request?" + urlencode({"session_dir": session})

    async def call(operation, request_id, **args):
        request = {"type": operation, "id": request_id, **args}
        if token:
            response = await asyncio.to_thread(submit_http, address, token, route, request)
        else:
            child.stdin.write(json.dumps(request).encode() + b"\n")
            await child.stdin.drain()
            while True:
                response = json.loads(await child.stdout.readline())
                if response["type"] != "event":
                    break
        assert response["type"] == "response" and response["id"] == request_id, response
        return response

    return call


def records(path):
    if not path.exists():
        return []
    return [json.loads(line) for line in path.read_text(encoding="utf-8").splitlines()]


def chat_rows(session):
    paths = list((session / ".conversation").rglob("conversation.sqlite"))
    if not paths:
        return []
    [journal] = paths
    with closing(sqlite3.connect(journal.as_uri() + "?mode=ro", uri=True)) as db:
        return [payload for payload, in db.execute("SELECT payload FROM journal ORDER BY sequence")]


async def exercise(root, profile, modules, call):
    session = previous = None
    expected = {"jsonl": [], "probe": []}
    stages = (("jsonl", "normal"), (None, "normal"), ("probe", "normal"),
              ("probe", "plan"), ("jsonl", "normal"))
    for step, (memory, mode) in enumerate(stages):
        before = chat_rows(session) if step else []
        if step:
            write_profile(profile, modules, memory, mode)
        # Wait for actual publication instead of sleeping or forcing a reload.
        async with asyncio.timeout(15):
            while True:
                info = (await call("config_summary", "config"))["output"]
                if info["module_epoch"] != previous:
                    break
                await asyncio.sleep(0.05)
        if session is None:
            session = Path(info["session_dir"])
            assert session.is_relative_to(root)
            assert not (session / "journal.jsonl").exists()
        else:
            assert info["module_epoch"] == previous + 1
            assert Path(info["session_dir"]) == session
        previous = info["module_epoch"]
        installed = memory is not None
        assert info["permission_mode"].lower() == mode
        assert ("remember_fact" in {t["name"] for t in info["registered_tools"]}) == installed
        catalog = (await call("command_catalog", "list"))["output"]
        help_text = (await call("execute_command", "help", text="/help"))["output"]["text"]
        assert ("remember" in {row["name"] for row in catalog}) == installed
        assert ("/remember " in help_text) == installed
        assert chat_rows(session) == before

        fact = f"Факт {step}"
        preference = f"  Предпочтение {step}\nсо второй строкой  "
        slash = await call("execute_command", "slash", text="/remember fact " + fact)
        direct = await call("remember", "direct", kind="preference", content=preference)
        allowed = installed and mode != "plan"
        assert slash["ok"] == direct["ok"] == allowed, (slash, direct)
        if allowed:
            assert slash["output"] == {"kind": "display", "text": f"stored (fact): {fact}"}
            assert direct["output"] == {"kind": "preference", "content": preference}
            expected[memory].extend([("fact", fact), ("preference", preference)])
        elif not installed:
            assert slash["error"] == direct["error"] == "remember_fact failed: unknown tool: remember_fact"
        else:
            assert slash["error"] == direct["error"] and "plan" in slash["error"].lower(), (slash, direct)

        stock = records(root / "memory.jsonl")
        probe = records(root / "probe.jsonl")
        assert [(x["kind"], x["content"]) for x in stock] == expected["jsonl"]
        assert [(x["item"]["kind"], x["item"]["content"]) for x in probe] == expected["probe"]
        assert all(x["attribution"]["agent"] is None for x in probe)
        assert len({x["attribution"]["execution_id"] for x in probe}) == len(probe)
        history = await call("history_summary", "history")
        assert history["output"]["messages"] == 0
    rows = [json.loads(payload[48:]) for payload in chat_rows(session)]
    assert len({row["session_id"] for row in rows}) == 1
    assert all(row["turn_id"] is None and row["entry"]["kind"] != "model_request_recorded" for row in rows)


async def run(root, binary, modules, transport):
    profile = root / "profile.json"
    write_profile(profile, modules, "jsonl")
    env = {"HOME": str(root), "PROTEUS_HOME": str(root), "TMPDIR": str(root),
           "PATH": os.defpath, "LANG": "C.UTF-8"}
    args = [str(binary), "--config", str(profile), "--cwd", str(root), "--new-session", "server", transport]
    token = None
    if transport == "http":
        token = secrets.token_hex(24)
        args.extend(["--host", "127.0.0.1", "--port", "0", "--token", token, "--ready-stdout"])
    child = await asyncio.create_subprocess_exec(
        *args, cwd=root, env=env, stdin=asyncio.subprocess.PIPE, stdout=asyncio.subprocess.PIPE,
        limit=4 * 1024 * 1024,
    )
    try:
        async with asyncio.timeout(75):
            call = await connect(child, token)
            await exercise(root, profile, modules, call)
            stopped = await call("shutdown", "stop")
            assert stopped["ok"]
            status = await child.wait()
            assert status == 0
    except Exception as error:
        error.add_note(f"Transport: {transport}")
        raise
    finally:
        if child.returncode is None:
            child.kill()
            await child.wait()
    print(f"ok: {transport} /remember and typed remember across jsonl → disabled → probe → plan → jsonl")


if __name__ == "__main__":
    if not __debug__:
        raise SystemExit("Checks require Python assertions. Run without -O.")
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--proteus", required=True, type=Path)
    parser.add_argument("--modules", required=True, type=Path)
    options = parser.parse_args()
    for transport in ("stdio", "http"):
        with tempfile.TemporaryDirectory(prefix=f"proteus-remember-{transport}-") as directory:
            asyncio.run(run(Path(directory).resolve(), options.proteus.resolve(strict=True),
                            options.modules.resolve(strict=True), transport))
