#!/usr/bin/env python3
"""Attribute a passed resume-idle case's sampled launch peaks (KiB, no GUI)."""
import argparse
import json
from pathlib import Path
import re


ROLES = {"binary": ("core", "backend"), "module": ("reference", "modules"),
         "storage": ("storage", "modules")}
PHASES = ("first_launch", "restart_launch")


def attribute(samples, phases, binaries):
    by_exe = {binaries[key]["path"]: role for key, role in ROLES.items()}
    if len(by_exe) != len(ROLES):
        raise ValueError("ambiguous benchmark executable roles")
    outputs = {phase: dict(samples=0, peaks={}) for phase in PHASES}
    for item in samples:
        phase = item.get("phase")
        if item.get("type") != "sample" or phase not in outputs:
            continue
        subject = item["subject"]
        if subject["memory_incomplete_pids"] != [] or any(
                (row["pid"], row["start_ticks"]) != (item["root_pid"], item["root_start_ticks"])
                for row in item["memory_unobserved_owned"]):
            raise ValueError("incomplete launch memory coverage")
        role_pss = {role: 0 for role, _ in ROLES.values()}
        observed = 0
        for row in item["processes"]:
            if row["group"] not in ("backend", "modules"):
                continue  # Match the measured subject; never count the observer.
            role = by_exe.get(row.get("exe"))
            if (role is None or role[1] != row["group"]
                    or type(row.get("Pss")) is not int or row["Pss"] < 0):
                raise ValueError("unattributable subject process")
            role_pss[role[0]] += row["Pss"]
            observed += 1
        if sum(role_pss.values()) != subject["pss_kib"] or observed != subject["process_count"]:
            raise ValueError("subject total/count disagrees with its process rows")
        at_sample = dict(sequence=item["sequence"], subject=subject["pss_kib"], **role_pss)
        out = outputs[phase]
        out["samples"] += 1
        for by in ("subject", "core", "storage"):
            old = out["peaks"].get(by)
            if old is None or at_sample[by] > old[by]:  # first observed tie wins
                out["peaks"][by] = at_sample
    for phase, out in outputs.items():
        expected = phases[phase]
        if (not out["samples"] or out["samples"] != expected["samples"]
                or out["peaks"]["subject"]["subject"] != expected["pss_kib"]["peak"]):
            raise ValueError(f"{phase}: raw samples disagree with saved phase count/peak")
    return outputs


def analyze(case, trace_scopes=False):
    report = json.loads((case/"report.json").read_text())
    parent = json.loads((case.parent/"report.json").read_text())
    invocation = json.loads((case.parent/"invocation.json").read_text())
    if (report["status"] != "passed" or report["mode"] != "resume-idle"
            or report["measurement"]["status"] != "measured" or report not in parent["runs"]
            or parent["binaries"] != invocation["binaries"]):
        raise ValueError("requires a successful resume-idle case with matching run receipts")
    binaries = invocation["binaries"]
    if any(not isinstance(binaries[key]["sha256"], str)
           or re.fullmatch(r"[0-9a-f]{64}", binaries[key]["sha256"]) is None for key in ROLES):
        raise ValueError("invalid executable identity")
    with (case/"samples.jsonl").open() as stream:
        samples = map(json.loads, stream)
        if trace_scopes:
            from trace_scope import capture_cold_scans, cold_scopes
            scans = []
            samples = capture_cold_scans(samples, scans)
        phases = attribute(samples, report["measurement"]["phases"], binaries)
    result = dict(unit="KiB PSS", messages=report["messages_per_session"], peers=report["peers"],
                repeat=report["repeat"], binary_sha256={role: binaries[key]["sha256"]
                    for key, (role, _) in ROLES.items()}, phases=phases)
    if trace_scopes:
        result["cold_scope_alignment"] = cold_scopes(case, report, parent, invocation, scans)
    return result


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("case", type=Path)
    parser.add_argument("--trace-scopes", action="store_true",
                        help="align cold single-peer scopes and complete PSS scans, excluding crossing scans")
    args = parser.parse_args()
    try:
        result = analyze(args.case, args.trace_scopes)
    except (KeyError, ValueError, TypeError) as error:
        parser.exit(1, f"Cannot attribute launch memory: {error}\n")
    except OSError as error:
        parser.exit(1, f"Cannot read benchmark evidence: {error.strerror}\n")
    print(json.dumps(result, indent=2))
