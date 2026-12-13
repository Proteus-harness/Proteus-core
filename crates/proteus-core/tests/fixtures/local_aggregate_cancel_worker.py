"""Private aggregate/v1 test worker. Write witnesses only in the test cwd."""
import json
import sys
import time
from pathlib import Path


def receive():
    data = sys.stdin.readline()
    return json.loads(data) if data else None


def reply(request, **payload):
    print(json.dumps({"jsonrpc": "2.0", "id": request["id"], **payload}), flush=True)


def witness(name, value):
    Path(name + ".tmp").write_text(value, encoding="ascii")
    Path(name + ".tmp").replace(name)


initialize = receive()
assert initialize["method"] == "initialize"
config = initialize["params"]
assert config["exports"] == [{
    "slot": "calculations", "module_id": "fixture", "contract_version": "v1",
    "composition": "select_one", "module_config": {}, "host_features": ["typed_sums"],
}]
witness("handshake", initialize["id"])
if sys.argv[1] == "hold-handshake":
    deadline = time.monotonic() + 5
    while not Path("release").is_file():
        assert time.monotonic() < deadline, "test did not release handshake"
        time.sleep(0.002)
reply(initialize, result={
    "protocol_version": "proteus.component/v1", "component_id": config["component_id"],
    "exports": [{
        "slot": "calculations", "module_id": "fixture", "contract_version": "v1",
        "composition": "select_one", "module_features": ["typed_sums"], "config_schema": None,
    }],
})

call = receive()
if call is not None:
    assert call["method"] == "calculation.aggregate"
    assert call["params"]["params"] == {"values": [5, -4, 10, 0]}
    witness("dispatch", call["id"])
    cancellation = receive()
    if cancellation is not None:
        assert cancellation["method"] == "$/cancelRequest"
        assert cancellation["params"]["invocation_id"] == call["id"]
        cause = cancellation["params"]["cause"]
        assert cause in ("user", "timeout")
        witness("cancellation", cause)
        reply(call, error={"code": -32800, "message": "canceled after dispatch"})
        # Broker owns normal worker shutdown; don't replace a terminal response
        # with competing component-exit evidence.
        sys.stdin.read()
