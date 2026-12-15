"""Literal path prefixes and the tool reply shared by Python search examples."""

from typing import Any


def normalize_prefix(prefix: str) -> str:
    offset = 0
    while prefix.startswith("./", offset):
        offset += 2
    return prefix[offset:]


def search_tool_result(
    call_id: Any, chunks: list[dict[str, Any]], **extra_metadata: Any,
) -> dict[str, Any]:
    output = "\n".join(
        f"{chunk['path']}:{chunk['metadata']['line']}: {chunk['content'].strip()}" for chunk in chunks
    )
    return {"result": {"call_id": call_id, "ok": True, "output": output or "(no matches)",
                       "content": [], "error": None,
                       "metadata": {"results": len(chunks), "chunks": chunks, **extra_metadata}}}
