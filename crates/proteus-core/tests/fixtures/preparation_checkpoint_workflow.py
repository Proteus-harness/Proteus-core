"""Exercise accepted preparation revision and lost-ack guards through workflow/v1."""
import json
import sys
import uuid
from pathlib import Path

here = Path(__file__).resolve()
sys.path[:0] = [str(here.parents[4] / "examples/modules"), str(here.parent)]
from component_runtime import HostError, ProtocolError, run_component
from workflow_fixture import assistant as message, initialize


def report(before, after):
    return {"changed": True, "user_message_replacements": [], "reason": "test", "input_messages": len(before), "output_messages": len(after), "original_token_estimate": None, "output_token_estimate": None, "trigger_tokens": None, "summary_source": "fixture", "skipped_reason": None, "summary": None, "metadata": None}


def prepare(context, history):
    return context.host_call("host.context.prepare", {"input": {"messages": history, "request": None, "token_estimate": None, "window_tokens": None, "reason": "test"}})


def checkpoint(context, history, new_messages, reports, target, bindings=()):
    return context.host_call("host.history.checkpoint", {"history": {"new_messages": new_messages, "history_replacement": history, "compactions": reports}, "tool_results": list(bindings), "preparation_target": target})


def success(text, new_messages):
    return {"status": "success", "result": {"output": {"text": text, "metadata": None}, "new_messages": new_messages, "history_replacement": None, "compactions": []}}


def invoke(context, method, params):
    if method != "run":
        raise ProtocolError("expected run")
    history = params["history"]
    mode = params["task"]["text"]
    if mode == "large_seed":
        return success("seeded", [message("seed " + str(i)) for i in range(40)])
    if mode == "seed":
        return success("seeded", [message("OLD ASSISTANT")])
    if mode in ("bound_tools", "growth_tools", "streamed_tools"):
        rows = []
        pending, captured = [], []
        for step in range({"growth_tools": 12, "streamed_tools": 3}.get(mode, 2)):
            call = {"id": str(uuid.uuid4()), "name": "checkpoint_probe", "args": {}, "surface": "function", "raw_arguments": None}
            if mode == "growth_tools":
                call["args"] = {"payload": str(step) + "x" * 8192}
            binding = {"call_id": call["id"], "execution_call": call, "message_id": str(uuid.uuid4()), "part_id": str(uuid.uuid4())}
            assistant = message("")
            assistant["parts"][0]["payload"] = {"ToolCall": {"call": call}}
            rows.append(assistant)
            pending.append(binding)
            ack = checkpoint(context, None, rows, [], None, pending)
            if mode == "streamed_tools" and ack["messages"] != history + rows + captured:
                raise ProtocolError("checkpoint omitted or reordered a captured result")
            result = context.host_call("host.tools.execute", {"task": params["task"], "call": call})
            if not result["ok"]:
                raise ProtocolError(f"probe tool failed: {result}")
            captured.append({"id": binding["message_id"], "role": "Tool", "phase": None, "name": None,
                         "tool_call_id": call["id"], "metadata": None,
                         "parts": [{"part_id": binding["part_id"], "provenance": "tool", "scope": "conversation",
                                     "payload": {"ToolResult": {"result": result}}}]})
            if mode != "streamed_tools":
                rows.extend(captured)
                captured.clear()
                pending.clear()
        rows.extend(captured)
        rows.append(message("accepted"))
        checkpoint(context, None, rows, [], None)
        return success("accepted", rows)
    if mode == "repeat":
        rows = [message("first")]
        first = checkpoint(context, None, rows, [], None)
        if checkpoint(context, None, rows, [], None) != first:
            raise ProtocolError("exact repeat changed the acknowledged checkpoint")
        rows.append(message("second"))
        if checkpoint(context, None, rows, [], None)["revision"] <= first["revision"]:
            raise ProtocolError("new content did not advance the checkpoint")
        return success("accepted", rows)
    proposal = prepare(context, history)
    target = proposal["target"]
    if target is None:
        raise ProtocolError("expected root target")
    if mode in ("stale", "stale_terminal"):
        appended = message("appended before stale proposal")
        accepted = checkpoint(context, None, [appended], [], None)
        if accepted["revision"] <= target["revision"]:
            raise ProtocolError("append did not advance revision")
        try:
            checkpoint(context, history, [appended], [report(history, history)], target)
        except HostError as error:
            if "stale context preparation target" not in str(error):
                raise ProtocolError(f"wrong rejection: {error}")
        else:
            raise ProtocolError("stale target accepted")
        if mode == "stale_terminal":
            return success("must be rejected", [message("REJECTED CANDIDATE")])
        fresh = prepare(context, accepted["messages"])
        checkpoint(context, None, [appended], [], fresh["target"])
        return success("stale rejected", [appended])
    if mode == "unbound_tool":
        call = {"id": str(uuid.uuid4()), "name": "checkpoint_probe", "args": {}, "surface": "function", "raw_arguments": None}
        result = context.host_call("host.tools.execute", {"task": params["task"], "call": call})
        if not result["ok"]:
            raise ProtocolError(f"probe tool failed: {result}")
        after = prepare(context, history)
        if after["target"] != target:
            raise ProtocolError("unbound tool changed root revision")
        return success("unbound tool preserved revision", [message("unbound result stays outside history")])
    if mode == "lost_ack":
        replacement = [item for item in history if item["role"] != "Assistant"]
        replacement.insert(1, message("COMMITTED PREPARATION"))
        checkpoint(context, replacement, [], [report(history, replacement)], target)
        # Simulate a caller failing before installing a received acknowledgement.
        return {"status": "error", "failure": {"message": "lost preparation acknowledgement", "history": {"new_messages": [], "history_replacement": history, "compactions": []}, "model_failure": None}}
    raise ProtocolError("unknown mode")

run_component(initialize, invoke)
