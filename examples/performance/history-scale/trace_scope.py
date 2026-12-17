"""Optional single-peer correlation of Core diagnostics with *whole* subject scans."""
import hashlib
from itertools import pairwise
import json
import math

SCOPES = ("storage.display.projected_open", "storage.snapshot.validate_records",
          "startup.display.cold", "startup.display.background_publish")


def peak_window(events, start, end, peak, guard):
    """Name the neighboring recorded marks only if they contain the whole peak scan."""
    marks = [e for e in events if e["event"] == "sample" and e["scope_id"] == start["scope_id"]]
    if not marks:
        return None
    marks.sort(key=lambda e: e["elapsed_us"])
    marks.insert(0, start)
    marks.append(end)
    if any(a["wall_time_ns"] >= b["wall_time_ns"] or a["elapsed_us"] >= b["elapsed_us"]
           for a, b in pairwise(marks)):
        return None
    lo, hi = peak["wall_ns"] - guard, peak["wall_ns"] + peak["duration_ns"] + guard
    for a, b in pairwise(marks):
        if a["wall_time_ns"] <= lo and hi <= b["wall_time_ns"]:
            return dict(after=a["phase"], before=b["phase"])
    return None


def spans(events, scans):
    """The clocks share a host. Widen scans by observed offset variations + µs rounding."""
    if not events or not scans:
        raise ValueError("no comparable timed trace or memory scans")
    def spread(values):
        low = high = next(values)
        for value in values:
            if value < low:
                low = value
            if value > high:
                high = value
        return high - low
    guard = (1000 + spread(e["wall_time_ns"] - e["elapsed_us"]*1000 for e in events)
             + spread(s["wall_ns"] - s["mono_ns"] for s in scans))
    markers = {name: ([], []) for name in SCOPES}
    for event in events:
        phase = event["phase"]
        if phase in markers:
            starts, finishes = markers[phase]
            if event["event"] == "begin":
                starts.append(event)
            elif event["event"] == "end":
                finishes.append(event)
    results = []
    for name, (starts, finishes) in markers.items():
        ends = {e["scope_id"]: e for e in finishes}
        ids = {start["scope_id"] for start in starts}
        if (None in ids or len(ids) != len(starts) or ids != ends.keys()
                or len(ends) != len(finishes)):
            raise ValueError("incomplete or ambiguous diagnostic scope")
        for start in starts:
            end = ends[start["scope_id"]]
            lo, hi = start["wall_time_ns"], end["wall_time_ns"]
            duration = end["elapsed_us"] - start["elapsed_us"]
            if hi < lo or duration < 0:
                raise ValueError("clock order not usable for diagnostic scope")
            contained = boundary = 0
            peak = None
            for s in scans:
                a, b = s["wall_ns"] - guard, s["wall_ns"] + s["duration_ns"] + guard
                if lo <= a and b <= hi:
                    contained += 1
                    if peak is None or s["pss_kib"] > peak["pss_kib"]:
                        peak = s
                elif a <= hi and b >= lo:
                    boundary += 1
            results.append(dict(scope=name, duration_us=duration, contained=contained, boundary=boundary,
                                peak={k:peak[k] for k in ("sequence","pss_kib","core_kib","modules_kib",
                                                          "duration_ns")} if peak else None))
            if peak is not None:
                results[-1]["peak"]["window"] = peak_window(events, start, end, peak, guard)
    return dict(clock_guard_ns=guard, scopes=results, absent=[name for name, (starts, _) in markers.items()
                                                           if not starts])


def cold_scopes(case, report, parent, invocation, scans):
    from measurement import memory_trace_receipt
    if (report["peers"] != 1 or invocation["arguments"].get("memory_trace") is not True):
        raise ValueError("scope alignment requires one traced resume-idle peer")
    path = case.parent / "memory-trace.jsonl"
    ready = report["measurement"]["readiness"]
    owner, = ready["first"]["peers"]
    receipt = report.get("trace_receipt")
    if receipt is None:
        if len(parent["runs"]) != 1:
            raise ValueError("legacy multi-case trace cannot be attributed to this case")
        receipt = memory_trace_receipt(path, 0, case, ready)
    if (receipt.get("validated") is not True or type(receipt["offset_bytes"]) is not int
            or receipt["offset_bytes"] < 0 or type(receipt["bytes"]) is not int or receipt["bytes"] <= 0):
        raise ValueError("invalid case trace receipt")
    events = []
    digest = hashlib.sha256()
    left = receipt["bytes"]
    with path.open("rb") as stream:
        stream.seek(receipt["offset_bytes"])
        while left:
            line = stream.readline(min(65537, left))
            if not line.endswith(b"\n") or len(line) > 65536:
                raise ValueError("truncated diagnostic receipt")
            left -= len(line)
            digest.update(line)
            row = json.loads(line)
            if row["pid"] == owner["pid"]:
                events.append({k:row[k] for k in ("phase","scope_id","elapsed_us","event","wall_time_ns")})
    if digest.hexdigest() != receipt["sha256"]:
        raise ValueError("diagnostic bytes differ from the case receipt")
    return spans(events, scans)


def capture_cold_scans(samples, scans):
    """Use the same decoded rows for launch attribution and scope alignment."""
    for item in samples:
        if item["type"] == "sample" and item["phase"] in (
                "first_launch", "first_resident_idle", "first_teardown"):
            if (item["subject"]["memory_incomplete_pids"] != [] or item["memory_unobserved_owned"] != []
                    or type(item.get("wall_time_ns")) is not int or type(item.get("monotonic_ns")) is not int
                    or not math.isfinite(item["scan_duration_seconds"]) or item["scan_duration_seconds"] < 0):
                raise ValueError("missing timing/coverage for scope alignment")
            core, modules = (item["groups"][g]["pss_kib"] for g in ("backend","modules"))
            if core + modules != item["subject"]["pss_kib"]:
                raise ValueError("inconsistent subject groups")
            scans.append(dict(sequence=item["sequence"], wall_ns=item["wall_time_ns"], mono_ns=item["monotonic_ns"],
                              duration_ns=math.ceil(item["scan_duration_seconds"]*1e9),
                              pss_kib=core+modules, core_kib=core, modules_kib=modules))
        yield item
