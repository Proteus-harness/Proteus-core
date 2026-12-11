"""Observe the synthetic JSONL display-view-v2 HEAD, not cache hits or page reads."""
import hashlib
import json
import os
from pathlib import Path


HEAD = ".storage-cache-" + hashlib.sha256(b"display-view-v2-head").hexdigest() + ".json"
MAX_BYTES = 65 * 1024 * 1024  # worker: 64 MiB value + 1 MiB envelope


def _no_float(_):
    # Synthetic fixture values are integer-only. Do not guess serde_json's float spelling.
    raise ValueError("non-integer fixture")


def _unique(pairs):
    value = dict(pairs)
    if len(value) != len(pairs):
        raise ValueError("duplicate field")
    return value


def display_head(entry, workspace):
    """Called only between process generations; return no paths, previews or IDs."""
    receipt = {"peer": entry["peer"], "status": "unverified"}
    try:
        with (Path(entry["session_dir"]) / HEAD).open("rb") as stream:
            size = os.fstat(stream.fileno()).st_size
            if not 0 < size <= MAX_BYTES:
                return receipt
            data = stream.read(size + 1)
        if len(data) != size:
            return receipt
        doc = json.loads(data, parse_float=_no_float, parse_constant=_no_float, object_pairs_hook=_unique)
        source, value = doc["source"], doc["value"]
        revision = source["revision"]
        key = json.loads(source["session"]["key"], object_pairs_hook=_unique)
        summary = value["summary"]
        compacted = entry.get("seed_compacted", False)
        model_rows = entry["model_history_rows"] if compacted else entry["rows"]
        transcript_rows = entry["rows"] + int(compacted)
        if (source["session"]["session_id"] != entry["session_id"] or key.get("version") != 1
                or key["path"] != entry["session_dir"] or key["workspace"] != workspace
                or key["parent_session_id"] is not None
                or source["content_sha256"] != entry["canonical_files"]["journal.jsonl"]
                or source != value["source"]["snapshot"] or value["format"] != 2
                or revision != entry["seed_revision"]
                or not all(type(v) is int for v in revision.values())
                or type(value["revision"]) is not int or value["revision"] != revision["history_revision"]
                or summary["session_id"] != entry["session_id"] or summary["session_dir"] != key["path"]
                or summary["workspace_path"] != workspace or summary.get("parent_session_id") is not None
                or any(type(n) is not int or n != model_rows for n in
                       (summary["message_count"], value["conversation"]["rows"]))
                or type(value["transcript"]["rows"]) is not int or value["transcript"]["rows"] != transcript_rows
                or value["usage"]["session_id"] != entry["session_id"]):
            return receipt
        encoded = json.dumps(value, ensure_ascii=False, sort_keys=True, separators=(",", ":")).encode()
        if doc["etag"] != hashlib.sha256(encoded).hexdigest():
            return receipt
        receipt.update(status="published_head", bytes=size, revision=revision, etag=doc["etag"])
    except FileNotFoundError:
        receipt["status"] = "head_absent"
    except (KeyError, TypeError, ValueError, OSError, RecursionError):
        pass
    return receipt


def require_state(cycle, receipts):
    expected = "head_absent" if cycle == "first" else "published_head"
    if not receipts or any(item["status"] != expected for item in receipts):
        raise ValueError(f"{cycle} requires {expected} for every peer; see display_heads in measurement.json")
