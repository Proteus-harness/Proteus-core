"""Post-measurement canonical journal verification."""
import hashlib
import json
import re
from collections import Counter
from itertools import islice
from pathlib import Path


def digest(path):
    with Path(path).open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def canonical_paths(session):
    """The durable paths captured in synthetic history-scale fixture manifests."""
    for path in sorted(session.rglob("*")):
        relative = path.relative_to(session)
        if (relative.name == "journal.jsonl" or "blobs" in relative.parts) and path.is_file():
            yield relative


def require_canonical_file_set(session, expected):
    actual = {str(path) for path in canonical_paths(session)}
    added = sorted(actual - expected.keys())
    deleted = sorted(expected.keys() - actual)
    if added or deleted:
        raise ValueError(f"canonical seed file set changed: added={added}, deleted={deleted}")


def read_blob(session, stored):
    # Pass the verified bytes straight to loads so the caller doesn't keep
    # them alive while the decoder builds the object tree.
    return json.loads(_verified_blob_bytes(session, stored))


def _verified_blob_bytes(session, stored):
    sha, size = stored["sha256"], stored["bytes"]
    relative = Path(stored["relative_path"])
    if not re.fullmatch(r"[0-9a-f]{64}", sha) or relative != Path("blobs") / f"{sha}.json":
        raise ValueError("invalid canonical blob reference")
    path = session / relative
    limit = 64 * 1024 * 1024
    if not path.resolve().is_relative_to(session) or not 0 <= size <= limit or path.stat().st_size > limit:
        raise ValueError("invalid canonical blob size or path")
    magic = b"PROTEUS-SHARED-BLOB-1\n"
    data = path.read_bytes()
    if data.startswith(magic):
        manifest = json.loads(data[len(magic):])
        if (manifest["bytes"] != size or manifest["sha256"] != sha
                or not 1 <= len(manifest["chunks"]) <= limit // (16 * 1024) + 1):
            raise ValueError("invalid canonical blob manifest")
        data = bytearray()
        for chunk in manifest["chunks"]:
            key, length = chunk["sha256"], chunk["bytes"]
            if not re.fullmatch(r"[0-9a-f]{64}", key) or not 0 < length <= min(65536, size - len(data)):
                raise ValueError("invalid canonical blob chunk")
            part = session / "blobs" / "shared" / f"{key}.bin"
            if not part.resolve().is_relative_to(session) or part.stat().st_size != length:
                raise ValueError("canonical blob chunk size/path mismatch")
            content = part.read_bytes()
            if len(content) != length or hashlib.sha256(content).hexdigest() != key:
                raise ValueError("canonical blob chunk hash mismatch")
            data.extend(content)
    if len(data) != size or hashlib.sha256(data).hexdigest() != sha:
        raise ValueError("canonical blob size/hash mismatch")
    return data


def compact_size(value):
    # Synthetic fixture values use the same compact UTF-8 representation as the writer.
    return len(json.dumps(value, ensure_ascii=False, allow_nan=False, separators=(",", ":")).encode())


def unpack_messages(session, kind, payload, expanded):
    """Resolve the two packed locations used by the hook-free history-scale profile."""
    limit = 64 * 1024 * 1024
    if type(expanded) is not int or not 0 < expanded <= limit:
        raise ValueError("invalid expanded canonical payload size")
    if kind == "history_mutated":
        parent = payload
    elif kind == "model_request_recorded":
        parent = payload["request"]
    else:
        raise ValueError(f"unsupported packed history-scale record: {kind}")
    sequence = parent["messages"]
    if not isinstance(sequence, dict) or sequence.keys() != {"head", "count", "json_bytes"}:
        raise ValueError("invalid canonical message sequence descriptor")
    key, remaining, size = sequence["head"], sequence["count"], sequence["json_bytes"]
    if (type(size) is not int or not 0 < size <= limit
            or type(remaining) is not int or not 16 <= remaining <= size // 2
            or compact_size(payload) - compact_size(sequence) + size != expanded):
        raise ValueError("canonical message sequence count/size mismatch")
    messages, actual = [], 2  # brackets around the joined array
    while remaining:
        if not isinstance(key, str) or re.fullmatch(r"[0-9a-f]{64}", key) is None:
            raise ValueError("invalid canonical message node reference")
        node_path = session / "blobs" / "shared" / (key + ".bin")
        if not node_path.resolve().is_relative_to(session):
            raise ValueError("invalid canonical message node path")
        length = node_path.stat().st_size
        if length > limit:
            raise ValueError("invalid canonical message node size/path")
        with node_path.open("rb") as stream:
            raw = stream.read(length + 1)
        if len(raw) != length or hashlib.sha256(raw).hexdigest() != key:
            raise ValueError("canonical message node hash mismatch")
        node = json.loads(raw)
        del raw  # Do not retain the encoded node during compact_size.
        if (not isinstance(node, dict) or node.keys() - {"previous", "messages"}
                or not isinstance(node.get("messages"), list)
                or len(node["messages"]) != (remaining - 1) % 16 + 1):
            raise ValueError("invalid canonical message node shape/count")
        group = node["messages"]
        actual += compact_size(group) - 2 + bool(messages)
        if actual > size:
            raise ValueError("canonical message sequence exceeds declared bytes")
        # Nodes arrive newest first. Keep one flat list instead of retaining every block.
        messages.extend(reversed(group))
        remaining -= len(group)
        key = node.get("previous")
    if key is not None or actual != size:
        raise ValueError("canonical message sequence length/bytes mismatch")
    messages.reverse()
    parent["messages"] = messages


def records(session):
    session = Path(session).resolve()
    previous = None
    with (session / "journal.jsonl").open(encoding="utf-8") as stream:
        for line in stream:
            record = json.loads(line)
            if record["schema_version"] != 21:
                raise ValueError("expected canonical journal schema 21")
            sequence = record["session_seq"]
            if previous is not None and sequence != previous + 1:
                raise ValueError("journal sequence gap")
            previous = sequence
            stored = record["payload"]
            if stored["storage"] == "inline":
                payload = stored["value"]
            elif stored["storage"] == "blob":
                payload = read_blob(session, stored)
            else:
                raise ValueError("unsupported canonical payload storage")
            if record.get("message_sequence_bytes") is not None:
                unpack_messages(session, record["kind"], payload, record["message_sequence_bytes"])
            yield record, payload
            # Drop decoded data before reading and decoding the next line.
            del record, stored, payload, line


def text(message):
    return "\n".join(part["payload"]["Text"]["text"] for part in message["parts"]
                     if "Text" in part["payload"])


def message_digest(messages):
    count, digest, _ = _message_digests(messages)
    return count, digest


def _message_digests(messages, tail_start=0):
    """Encode each row once, including when the model keeps a strict suffix."""
    value = hashlib.sha256()
    tail = hashlib.sha256() if tail_start else None
    count = 0
    encode = json.JSONEncoder(ensure_ascii=False, sort_keys=True, separators=(",", ":")).encode
    for message in messages:
        # IDs, part IDs, roles, metadata and text must all survive unchanged.
        encoded = encode(message).encode()
        size = len(encoded).to_bytes(8, "little")
        value.update(size)
        value.update(encoded)
        if tail is not None and count >= tail_start:
            tail.update(size)
            tail.update(encoded)
        count += 1
    digest = value.hexdigest()
    return count, digest, tail.hexdigest() if tail is not None else digest


def _request_history_digest(messages):
    # Hash the prefix without copying a decoded JSON array. Keep the old
    # slicing semantics for all other shapes.
    if type(messages) is list:
        return message_digest(islice(messages, max(0, len(messages) - 1)))
    return message_digest(messages[:-1])


def _initial_batch(source, expected_rows):
    first = next(source, None)
    if first is None:
        return
    record, payload = first
    appends = 1
    last_revision = payload.get("new_revision")
    if record["kind"] == "history_mutated" and payload["mutation"] == "append":
        messages = payload["messages"]
        while 0 < len(messages) < expected_rows:
            following = next(source, None)
            if following is None:
                break
            entry, change = following
            if (entry["kind"] != "history_mutated" or change["mutation"] != "append"
                    or change.get("compaction") or not change["messages"]
                    or len(messages) + len(change["messages"]) > expected_rows
                    or change.get("previous_revision") != last_revision
                    or entry.get("turn_id") != record.get("turn_id")
                    or entry["session_id"] != record["session_id"]
                    or entry.get("thread_id") != record.get("thread_id")):
                raise ValueError("incomplete initial typed-seeder appends")
            messages.extend(change["messages"])
            appends += 1
            last_revision = change.get("new_revision")
    yield record, payload, appends


def seed_records(session, expected_rows):
    """Present the initial typed-seeder appends as one logical display corpus."""
    source = iter(records(session))
    # Finish the batch frame before reading requests so it doesn't keep
    # the initial corpus alive while the rest of the journal is decoded.
    yield from _initial_batch(source, expected_rows)
    for record, payload in source:
        yield record, payload, 1
        del record, payload


def seed_summary(session, expected_rows, text_repeats, model_history_rows=None,
                 seed_model_requests=0, request_payload_kib=0):
    if model_history_rows is not None and not 1 <= model_history_rows <= expected_rows:
        raise ValueError("model history must retain 1..ROWS messages")
    seed = None
    mutations = 0
    physical_mutations = 0
    requests, responses = set(), set()
    for record, payload, group_size in seed_records(session, expected_rows):
        kind = record["kind"]
        if kind == "model_request_recorded" and seed_model_requests:
            if (seed is None or record.get("turn_id") is not None or payload.get("origin") != "auxiliary"
                    or payload.get("owner") != {"owner": "workflow"}):
                raise ValueError("unexpected synthetic auxiliary request attribution")
            exchange = payload["exchange_id"]
            messages = payload["request"]["messages"]
            if (exchange in requests or len(requests) >= seed_model_requests or not messages
                    or _request_history_digest(messages) != (seed["model_history_rows"], seed["model_messages_sha256"])):
                raise ValueError("synthetic request lost canonical history or duplicated an exchange")
            extra = messages[-1]
            content = text(extra)
            size = request_payload_kib * 1024
            # Check the fill in place; x*+ avoids backtracking over a bad final byte.
            if (extra["role"] != "System" or len(extra["parts"]) != 1 or not content.isascii()
                    or len(content) != size
                    or (size and not re.fullmatch(r"SYNTHETIC_REQUEST_PAYLOAD_x*+", content))):
                raise ValueError("synthetic request payload differs from declared bytes")
            requests.add(exchange)
            del messages, extra, content, record, payload
            continue
        if kind == "model_response_recorded" and seed_model_requests:
            exchange = payload["exchange_id"]
            if (exchange not in requests or exchange in responses or record.get("turn_id") is not None
                    or payload["outcome"].get("status") != "response"):
                raise ValueError("synthetic response lifecycle mismatch")
            responses.add(exchange)
            continue
        if kind != "history_mutated":
            raise ValueError("expected only typed-seeder history mutations")
        if requests:
            raise ValueError("synthetic exchanges must follow immutable history mutations")
        mutations += 1
        physical_mutations += group_size
        messages = payload["messages"]
        if seed is not None:
            report = payload.get("compaction") or {}
            if (mutations != 2 or model_history_rows is None or payload["mutation"] != "replace"
                    or report.get("changed") is not True or report.get("summary_source") != "history-scale-fixture-tail"
                    or report.get("input_messages") != expected_rows or report.get("output_messages") != model_history_rows
                    or message_digest(messages) != (model_history_rows, seed["model_messages_sha256"])):
                raise ValueError("expected exactly the declared synthetic tail compaction")
            seed["seed_compaction"] = report
            del messages, record, payload
            continue
        if payload["mutation"] != "append" or payload.get("compaction"):
            raise ValueError("expected one fresh typed-seeder history append")
        if len(messages) != expected_rows or len({message["id"] for message in messages}) != expected_rows:
            raise ValueError("seed message count/identity mismatch")
        for index, message in enumerate(messages):
            expected = f"Fixture row {index}\n" + "Синтетический текст для замера памяти и прокрутки. " * text_repeats
            if text(message) != expected or message["role"] != ("User" if index % 2 == 0 else "Assistant"):
                raise ValueError(f"typed fixture text/role mismatch at row {index}")
        start = len(messages) - model_history_rows if model_history_rows is not None else 0
        count, sha, active_sha = _message_digests(messages, start)
        active = islice(messages, start, None) if start else messages
        seed = dict(rows=count, display_rows=count, messages_sha256=sha, session_id=record["session_id"],
                    model_history_rows=count - start, model_messages_sha256=active_sha,
                    model_ids=[message["id"] for message in active], seed_compaction=None,
                    head=[dict(message_id=message["id"], text=text(message)) for message in messages[:50]],
                    tail=[dict(message_id=message["id"], text=text(message)) for message in messages[-50:]],
                    ids=[message["id"] for message in messages])
        del active, messages, record, payload
    if seed is None:
        raise ValueError("empty canonical seed journal")
    if mutations != (2 if model_history_rows is not None else 1):
        raise ValueError("declared synthetic compaction is missing")
    if len(requests) != seed_model_requests or responses != requests:
        raise ValueError("declared synthetic model exchanges are missing")
    seed["history_mutations"] = physical_mutations
    seed["stored_model_requests"] = len(requests)
    seed["stored_request_extra_payload_bytes"] = len(requests) * request_payload_kib * 1024
    return seed


def verify_active(session, seed, rounds):
    ui_ids = set(seed["ids"])
    ids = set(seed.get("model_ids", seed["ids"]))
    excluded_ids = ui_ids - ids
    del ui_ids  # Do not retain the full display index while decoding records.
    active_rows = seed.get("model_history_rows", seed["rows"])
    active_sha = seed.get("model_messages_sha256", seed["messages_sha256"])
    first_requests = {}
    settled = []
    final_seed_sha = None
    count = 0
    requests = Counter()
    initial_mutations = 0
    seeded_ui_verified = False
    declared_compaction_seen = False
    for record, payload, _ in seed_records(session, seed["rows"]):
        kind = record["kind"]
        if kind == "history_mutated":
            messages = payload["messages"]
            if initial_mutations == 0:
                if (payload["mutation"] != "append" or payload.get("compaction")
                        or message_digest(messages) != (seed["rows"], seed["messages_sha256"])):
                    raise ValueError("seed append changed")
                initial_mutations += 1
                seeded_ui_verified = True
                count = len(messages)
                if not seed.get("seed_compaction"):
                    final_seed_sha = active_sha
                del messages, record, payload
                continue
            if payload.get("compaction"):
                if (initial_mutations != 1 or requests or settled or declared_compaction_seen
                        or payload["mutation"] != "replace" or payload["compaction"] != seed.get("seed_compaction")
                        or message_digest(messages) != (active_rows, active_sha)):
                    raise ValueError("fixture unexpectedly compacted history")
                declared_compaction_seen = True
                initial_mutations += 1
                count = len(messages)
                final_seed_sha = active_sha
                del messages, record, payload
                continue
            seen_count, sha = message_digest(message for message in messages if message["id"] in ids)
            if payload["mutation"] in ("replace", "checkpoint"):
                # A plain Replace would clear the durable UI transcript.
                if payload["mutation"] == "replace":
                    raise ValueError("uncompacted replacement would reset persistent UI history")
                if seen_count != active_rows or sha != active_sha:
                    raise ValueError("history checkpoint/replacement discarded or changed seeded rows")
                if excluded_ids and any(message["id"] in excluded_ids for message in messages):
                    raise ValueError("checkpoint reintroduced compacted-away model messages")
                final_seed_sha = sha
                count = len(messages)
            elif payload["mutation"] == "append":
                count += len(messages)
                if seen_count:
                    if seen_count != active_rows or sha != active_sha:
                        raise ValueError("seed append changed")
                    final_seed_sha = sha
            del messages, record, payload
        elif kind == "model_request_recorded":
            turn = record["turn_id"]
            requests[turn] += 1
            messages = payload["request"]["messages"]
            seen_count, sha = message_digest(message for message in messages if message["id"] in ids)
            if (seen_count != active_rows or sha != active_sha
                    or (excluded_ids and any(message["id"] in excluded_ids for message in messages))):
                raise ValueError("model request lost or changed seeded canonical messages")
            first_requests.setdefault(turn, dict(total_messages=len(messages), seeded_messages=seen_count))
            del messages, record, payload
        elif kind == "turn_settled":
            if payload["status"] != "success":
                raise ValueError(f"peer turn failed: {payload}")
            settled.append(record["turn_id"])
    total_requests = sum(requests.values())
    if (len(settled) != rounds or len(set(settled)) != rounds or None in settled
            or requests != dict.fromkeys(settled, 2)):
        raise ValueError(f"turn/model request count mismatch: {len(settled)}, {len(requests)}, {total_requests}")
    if (not seeded_ui_verified or declared_compaction_seen != bool(seed.get("seed_compaction"))
            or count <= active_rows or final_seed_sha != active_sha):
        raise ValueError("active history did not preserve seeded corpus")
    return dict(settled_turn_ids=settled, model_requests=total_requests, final_messages=count,
                seeded_messages=seed["rows"], seeded_messages_sha256=seed["messages_sha256"],
                display_rows=seed["rows"], model_history_rows=active_rows,
                active_seed_messages_sha256=final_seed_sha,
                first_requests=first_requests)
