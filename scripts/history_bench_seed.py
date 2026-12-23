"""Bounded conversation/v1 seed and cold verification for history_bench.py."""

import hashlib
import json
import math
import os
from pathlib import Path
import select
import subprocess
import time
import uuid


MIB = 1024**2
ANCHOR = "History benchmark anchor."
HIDDEN = "HIDDEN-BENCH-"
EXPORT = {"slot": "session_storage", "module_id": "conversation"}
RPC_TIMEOUT = 300
MAX_REPLY = 10 * MIB


def encoded(value):
    return json.dumps(value, ensure_ascii=False, separators=(",", ":"), sort_keys=True).encode()


def digest(data):
    return hashlib.sha256(data).hexdigest()


def require(condition, message):
    if not condition:
        raise ValueError(message)


def uid():
    return str(uuid.uuid4())


class Storage:
    """Use the component contract, including writer fencing, never edit the database."""

    def __init__(self, binary, env, cwd):
        self.command = binary
        self.env = {**env, "PROTEUS_MODULE_MAX_FRAME_BYTES": str(128 * MIB)}
        self.cwd = cwd
        self.seq = 0

    def __enter__(self):
        self.worker = subprocess.Popen([self.command], cwd=self.cwd, env=self.env,
                                       stdin=subprocess.PIPE, stdout=subprocess.PIPE, bufsize=0)
        for stream in (self.worker.stdin, self.worker.stdout):
            os.set_blocking(stream.fileno(), False)
        self.read_ahead = bytearray()
        return self

    def __exit__(self, kind, *_):
        if kind:
            self.worker.kill()
        self.worker.stdin.close()
        self.worker.stdout.close()
        try:
            code = self.worker.wait(timeout=10)
        except subprocess.TimeoutExpired:
            self.worker.kill()
            self.worker.wait()
            raise
        if not kind:
            require(code == 0, f"storage exited with code {code}")

    @staticmethod
    def wait(poller, deadline, method, stage):
        left = deadline - time.monotonic()
        if left <= 0 or not poller.poll(math.ceil(left * 1000)):
            raise TimeoutError(f"storage {method} timed out {stage}")

    def exchange(self, frame, method):
        # One deadline covers backpressure on stdin as well as stdout stalled
        # at any byte. A crash or half-reply cannot hang seeding/verification.
        deadline = time.monotonic() + RPC_TIMEOUT
        write_fd = self.worker.stdin.fileno()
        poller = select.poll()
        poller.register(write_fd, select.POLLOUT)
        outbound = memoryview(frame + b"\n")
        while outbound:
            self.wait(poller, deadline, method, "writing request")
            try:
                outbound = outbound[os.write(write_fd, outbound):]
            except BlockingIOError:
                continue

        read_fd = self.worker.stdout.fileno()
        poller.unregister(write_fd)
        poller.register(read_fd, select.POLLIN)
        reply = self.read_ahead
        self.read_ahead = bytearray()
        scan = 0
        while True:
            newline = reply.find(b"\n", scan, MAX_REPLY)
            if newline != -1:
                if newline + 1 < len(reply):
                    self.read_ahead = reply[newline + 1:]
                    del reply[newline + 1:]
                return reply
            if len(reply) >= MAX_REPLY:
                break
            self.wait(poller, deadline, method, "reading reply")
            try:
                chunk = os.read(read_fd, min(64 * 1024, MAX_REPLY - len(reply)))
            except BlockingIOError:
                continue
            if not chunk:
                break
            scan = len(reply)
            reply.extend(chunk)
        raise ValueError("missing or oversized storage reply")

    def rpc(self, method, params):
        key = f"h:1:{self.seq}"
        self.seq += 1
        if method == "execute":
            params = dict(export=EXPORT, params=params,
                          lineage=dict(root_invocation_id=key, parent_invocation_id=None, depth=0))
        frame = encoded(dict(jsonrpc="2.0", id=key, method=method, params=params))
        require(len(frame) < 8 * MIB, "oversized seed frame")
        reply = json.loads(self.exchange(frame, method))
        require(reply.get("id") == key and "result" in reply,
                f"storage {method}: {str(reply.get('error'))[:500]}")
        return reply["result"]

    def initialize(self):
        export = dict(EXPORT, contract_version="v1", composition="select_one",
                      module_config={}, host_features=[])
        self.rpc("initialize", dict(protocol_version="proteus.component/v1",
                                    component_id="history-bench", exports=[export]))

    def execute(self, operation, **fields):
        return self.rpc("execute", dict(operation=operation, **fields))


def weight(value):
    # history_delta_v1 retention weight, not the length of the UTF-8 frame.
    if isinstance(value, dict):
        return 32 + sum(96 + len(k.encode()) + weight(v) for k, v in value.items())
    if isinstance(value, list):
        return 32 + sum(map(weight, value))
    return 32 + (len(value.encode()) if isinstance(value, str) else 0)


def message(role, payload, call_id=None):
    provenance = {"Assistant": "model", "Tool": "tool", "User": "user"}[role]
    part = dict(part_id=uid(), provenance=provenance, scope="conversation", payload=payload)
    return dict(id=uid(), role=role, parts=[part], tool_call_id=call_id,
                name=None, metadata=None, phase=None)


def block_id(*fields):
    # working/blocks.rs: hash framed visible fields, occurrence zero. A unique
    # prefix per block means the ordinal never depends on call or message IDs.
    key = hashlib.sha256()
    for field in fields:
        data = field.encode()
        key.update(len(data).to_bytes(8, "big"))
        key.update(data)
    return digest(key.digest() + bytes(8))[:24]


def blocks(size, mixed, display_tail=0, tool_groups=None):
    yield None, [message("User", {"Text": {"text": ANCHOR}})]
    small = 4096 if mixed else 0
    large = tool_groups or 64
    base, extra = divmod(size - (small + display_tail) * 64, large)
    for index in range(small + large):
        length = 64 if index < small else base + int(index - small < extra)
        prefix = f"{HIDDEN}{index:05d}:"
        text = prefix + "x" * (length - len(prefix))
        if (not mixed and not tool_groups) or index < small:
            yield block_id("[assistant]", text), [message("Assistant", {"Text": {"text": text}})]
        else:
            key = f"archive-{index}" if tool_groups else f"historical-{index}"
            path = "archive.txt"
            call = dict(id=key, name="read_file", args={"path": path},
                        surface="function", raw_arguments=None)
            result = dict(call_id=key, ok=True, output=text, content=[], error=None, metadata=None)
            # In density mode each archived exchange has the same three
            # roles. Only the number of groups and the output length vary.
            prelude = []
            if tool_groups:
                prelude.append(message("Assistant", {"Reasoning": {"text": "synthetic", "signature": None}}))
            yield block_id("[1 file]", path, "[1 file result]", text), prelude + [
                message("Assistant", {"ToolCall": {"call": call}}),
                message("Tool", {"ToolResult": {"result": result}}, key),
            ]
    # Optional UI control: keep the archive and model workload, but put a
    # byte-stable, fully excluded page at the end for the transcript renderer.
    for index in range(display_tail):
        text = f"{HIDDEN}tail-{index:05d}:".ljust(64, "t")
        yield block_id("[assistant]", text), [message("Assistant", {"Text": {"text": text}})]


def batches(size, mixed, ids, display_tail, tool_groups=None):
    batch = []
    length = 0
    for key, group in blocks(size, mixed, display_tail, tool_groups):
        if key:
            ids.append(key)
        n = len(encoded(group))
        if length + n > 4 * MIB:
            yield batch
            batch, length = [], 0
        batch.extend(group)
        length += n
    if batch:
        yield batch


def seed(binary, env, workspace, size, mixed, display_tail=0, tool_groups=None):
    ids, records = [], []
    count, json_bytes, base_weight = 0, 1, 32
    session_id, thread = uid(), uid()
    with Storage(binary, env, workspace) as storage:
        storage.initialize()
        descriptor = storage.execute("create", config_root=env["PROTEUS_CONFIG_HOME"],
                                     workspace_path=str(workspace), session_id=session_id,
                                     parent_session_id=None)["descriptor"]
        writer = storage.execute("acquire_writer", session=descriptor["session"])
        revision = writer["revision"]
        for rows in batches(size, mixed, ids, display_tail, tool_groups):
            rev = revision["history_revision"]
            payload = dict(previous_revision=rev, new_revision=rev + 1, mutation="append",
                           messages=rows, compaction=None, tool_results=[])
            op = uid()
            commit = dict(lease=writer["lease"], operation_id=op, expected=revision,
                          timestamp_ms=descriptor["created_at_ms"] + rev,
                          attribution=dict(execution_id=None, thread_id=thread, turn_id=None),
                          entry=dict(kind="history_mutated", payload=payload))
            ack = storage.execute("commit", commit=commit)["ack"]
            revision = ack["revision"]
            saved = ack["record"]["entry"]["payload"]["messages"]
            require(ack["operation_id"] == op and revision["history_revision"] == rev + 1
                    and saved == rows, "storage changed seed rows or revision")
            count += len(saved)
            json_bytes += len(encoded(saved)) - 1
            base_weight += weight(saved) - 32
            records.append((ack["record"]["session_seq"], digest(encoded(ack["record"]))))
        storage.execute("release_writer", lease=writer["lease"])

    # Bootstrap the previous published IDs, not an already accepted exclusion.
    # BeforeContext must validate the draft and archive the actual live blocks.
    folder = Path(env["PROTEUS_HOME"]) / "working-context" / digest(os.fsencode(workspace)) / session_id
    for path in (folder.parent.parent, folder.parent, folder, folder / "work"):
        path.mkdir(mode=0o700)
    memory = dict(version=1, sessionID=session_id, baseRevision=0, notes="", exclude=[])
    (folder / "last-good.json").write_bytes(encoded(memory))
    (folder / "index.jsonl").write_bytes(b"".join(encoded(dict(id=i)) + b"\n" for i in ids))
    (folder / "work/memory.json").write_bytes(encoded(dict(memory, exclude=ids)))
    info = dict(hidden_bytes=size, hidden_blocks=len(ids), seed_rows=count, appends=len(records),
                seed_json_bytes=json_bytes, seed_base_weight=base_weight)
    return descriptor, folder, ids, records, info


def verify_journal(binary, env, workspace, descriptor, records, expected_calls, output):
    calls, results, turns = [], [], []
    with Storage(binary, env, workspace) as storage:
        storage.initialize()
        snapshot = storage.execute("open_snapshot", session=descriptor["session"])["snapshot"]
        for seq, expected in records:
            page = storage.execute("read_records", snapshot=snapshot, after_seq=seq - 1, limit=1)["page"]
            require(len(page["records"]) == 1 and digest(encoded(page["records"][0])) == expected,
                    f"cold journal mismatch at sequence {seq}")
        cursor = records[-1][0]
        while cursor < snapshot["revision"]["session_seq"]:
            page = storage.execute("read_records", snapshot=snapshot, after_seq=cursor, limit=128)["page"]
            require(page["records"], "incomplete journal after cancellation")
            for record in page["records"]:
                cursor += 1
                require(record["session_seq"] == cursor, "journal sequence gap")
                entry = record["entry"]
                data = entry["payload"]
                if entry["kind"] == "turn_settled":
                    turns.append(data["status"])
                elif entry["kind"] == "tool_call_recorded" and data["phase"]["phase"] == "requested":
                    calls.append(data["call"]["id"])
                elif entry["kind"] == "tool_result_recorded":
                    result = data["result"]
                    require(result["ok"] and result["output"] == output, "incorrect durable tool result")
                    results.append(result["call_id"])
                elif entry["kind"] == "history_mutated":
                    require(data["mutation"] != "replace" and not data["compaction"],
                            "unexpected history replacement or compaction")
        storage.execute("release_snapshot", snapshot=snapshot)
    require(turns == ["canceled", "success"], f"wrong journal turn status: {turns}")
    require(calls == results == expected_calls, "journal lost or reordered calls/results")
    return dict(seed_records_matched=len(records), tool_pairs_matched=len(calls), turns=turns)
