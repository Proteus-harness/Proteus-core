"""Sampling/control helpers shared by read-only and active history workloads."""
import hashlib
import json
import os
from pathlib import Path
import re
import signal
import statistics
import subprocess
import sys
import time

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "common"))
from proc_sampler import PHASE_INTERVAL_POLICY, Recorder, Tree, table


def classifier(args):
    backend = str(args.binary)
    modules = (str(args.module), str(args.storage))

    def classify(row):
        executable = row.get("exe", "")
        if executable == backend:
            return "backend"
        if executable in modules:
            return "modules"
        # The short Python exec adapter belongs to launch overhead, not Core.
        return "controller"
    return classify


def memory_trace_receipt(path, offset, case, ready=None):
    """Only bytes appended for this case count; never include trace strings in the receipt."""
    owners = {}
    with (case / "samples.jsonl").open() as samples:
        for item in map(json.loads, samples):
            if item["type"] != "sample":
                continue
            for row in item["processes"]:
                if row["group"] == "backend":
                    pid, start = row["pid"], row["start_ticks"]
                    if owners.setdefault(pid, start) != start:
                        raise ValueError("ambiguous reused backend PID in trace case")
    if ready is not None:
        expected = [(peer["pid"], peer["start_ticks"]) for cycle in ("first", "restart")
                    for peer in ready[cycle]["peers"]]
        if len(expected) != len(owners) or set(expected) != set(owners.items()):
            raise ValueError("trace owners disagree with first/restart backend readiness")
    if not path.is_file():
        raise ValueError("requested memory trace missing; check Core memory-diagnostics feature")
    fields = {"id", "scope_id", "parent_scope_id", "pid", "elapsed_us", "wall_time_ns",
              "event", "phase", "rss_bytes", "vm_hwm_bytes", "glibc_allocator_totals_proxy", "counts"}
    def uint(value):
        return type(value) is int and value >= 0
    def counters(value):
        return isinstance(value, dict) and all(re.fullmatch(r"[a-zA-Z][a-zA-Z0-9_]*", k)
                                               and uint(v) for k, v in value.items())
    def unique(keys):
        result = dict(keys)
        if len(result) != len(keys):
            raise ValueError("duplicate field in memory trace")
        return result
    seen, complete = set(), set()
    records = 0
    sha = hashlib.sha256()
    with path.open("rb") as stream:
        stream.seek(offset)
        while raw := stream.readline(65537):
            if len(raw) > 65536 or not raw.endswith(b"\n"):
                raise ValueError("incomplete or oversized memory trace record")
            try:
                entry = json.loads(raw, object_pairs_hook=unique)
            except (ValueError, UnicodeError):
                raise ValueError("invalid memory trace JSON") from None
            if (not isinstance(entry, dict) or entry.keys() != fields
                    or not all(uint(entry[k]) for k in ("id", "pid", "elapsed_us", "wall_time_ns"))
                    or not entry["wall_time_ns"]
                    or not all(entry[k] is None or uint(entry[k])
                               for k in ("scope_id", "parent_scope_id", "rss_bytes", "vm_hwm_bytes"))
                    or entry["event"] not in ("begin", "sample", "end", "point")
                    or not isinstance(entry["phase"], str)
                    or not re.fullmatch(r"[a-zA-Z][a-zA-Z0-9_.]*", entry["phase"])
                    or not counters(entry["counts"])):
                raise ValueError("invalid content-free memory trace schema")
            allocator = entry["glibc_allocator_totals_proxy"]
            if allocator is not None and (not counters(allocator) or allocator.keys() !=
                    {"arena_bytes", "uordblks_bytes", "fordblks_bytes", "hblkhd_bytes"}):
                raise ValueError("invalid memory trace allocator counters")
            if entry["pid"] not in owners:
                raise ValueError("trace row belongs to an unmeasured backend")
            seen.add(entry["pid"])
            if entry["event"] == "point" and entry["phase"] == "startup.http.launch.ready":
                complete.add(entry["pid"])
            records += 1
            sha.update(raw)
        size = stream.tell() - offset
    if not seen or seen != owners.keys() or (ready is not None and complete != seen):
        raise ValueError("missing memory trace for one or more measured backends")
    return dict(validated=True, offset_bytes=offset, bytes=size, sha256=sha.hexdigest(),
                records=records, backends=len(seen))


class Metrics:
    _PHASE_MEMORY = ("rss_kib", "pss_kib", "pss_swap_kib", "swap_pss_kib", "private_kib")

    def __init__(self, tree, case, args):
        self.tree, self.args = tree, args
        self.log = Recorder(tree, case / "samples.jsonl")
        self.small = []
        self.started = time.monotonic()

    def mark(self, phase, **details):
        return self.log.mark(phase, **details)

    def sample(self):
        event = self.tree.sample(self.log.phase)
        rows = [row for row in event["processes"] if row["group"] in ("backend", "modules")]
        subject = dict(Tree._memory_totals(rows), process_count=len(rows),
                       cpu_percent_one_core=sum(row["interval_cpu_percent_one_core"] or 0 for row in rows))
        subject["interval_counters"] = {field: sum((row["interval_counters"] or {}).get(field, 0) for row in rows)
                                        for field in ("cpu_ticks", "read_bytes", "write_bytes", "rchar", "wchar")}
        event["subject"] = subject
        self.log.write(event)
        # Only the exact configured controller root has a known exclusion
        # without an observed row. A non-root can have exec'd into the subject.
        controller = ((event["root_pid"], event["root_start_ticks"])
                      if self.tree.root_group == "controller" else None)
        unobserved = [item for item in event["memory_unobserved_owned"]
                      if (item["pid"], item["start_ticks"]) != controller]
        if not unobserved:
            # Full observations stay in samples.jsonl and the return value.
            # Retain only the fields used by summary() across the whole run.
            sample = {field: subject[field] for field in self._PHASE_MEMORY}
            sample.update(phase=event["phase"], interval_seconds=event["interval_seconds"],
                          phase_interval_eligible=event["phase_interval_eligible"],
                          cpu_percent_one_core=subject["cpu_percent_one_core"],
                          interval_counters=subject["interval_counters"])
            self.small.append(sample)
        if subject["pss_swap_kib"] > self.args.max_pss_mib * 1024:
            raise MemoryError(f"subject PSS+SwapPss exceeded {self.args.max_pss_mib} MiB")
        if subject["memory_incomplete_pids"]:
            raise RuntimeError(f"incomplete subject memory sample: {subject['memory_incomplete_pids']}")
        if unobserved:
            raise RuntimeError(f"unobserved owned processes: {unobserved}")
        if time.monotonic() - self.started > self.args.timeout:
            raise TimeoutError(f"case exceeded {self.args.timeout} seconds")
        return subject

    def pause(self, seconds, processes):
        deadline = time.monotonic() + seconds
        while time.monotonic() < deadline:
            if any(process.poll() is not None for process in processes):
                raise RuntimeError("a measured process exited during resident idle")
            self.sample()
            time.sleep(min(self.args.interval, max(0, deadline - time.monotonic())))

    def summary(self):
        phases = {}
        for phase in sorted({sample["phase"] for sample in self.small}):
            samples = [sample for sample in self.small if sample["phase"] == phase]
            phases[phase] = dict(samples=len(samples))
            for key in self._PHASE_MEMORY:
                values = [sample[key] for sample in samples]
                phases[phase][key] = dict(median=statistics.median(values), peak=max(values))
            intervals = [sample for sample in samples if sample.get("phase_interval_eligible") is True]
            excluded = [sample for sample in samples if sample.get("phase_interval_eligible") is not True]
            cpu = [sample["cpu_percent_one_core"] for sample in intervals]
            phases[phase]["cpu_percent_one_core"] = dict(median=statistics.median(cpu) if cpu else None,
                                                        peak=max(cpu) if cpu else None)
            phases[phase]["eligible_interval_samples"] = len(intervals)
            phases[phase]["excluded_interval_samples"] = len(excluded)
            phases[phase]["excluded_interval_seconds"] = sum(sample["interval_seconds"] or 0 for sample in excluded)
            phases[phase]["excluded_interval_counters"] = {
                field: sum(sample["interval_counters"][field] for sample in excluded)
                for field in ("cpu_ticks", "read_bytes", "write_bytes", "rchar", "wchar")}
            elapsed = sum(sample["interval_seconds"] for sample in intervals)
            phase_counters = {field: sum(sample["interval_counters"][field] for sample in intervals)
                              for field in ("cpu_ticks", "read_bytes", "write_bytes", "rchar", "wchar")}
            phases[phase]["observed_interval_counters"] = phase_counters
            phases[phase]["observed_interval_seconds"] = elapsed
            phases[phase]["cpu_percent_one_core_weighted_mean"] = (
                100 * phase_counters["cpu_ticks"] / self.tree.clock_ticks / elapsed if elapsed else None)
        observed = [row for row in self.tree.last.values() if row["group"] in ("backend", "modules")]
        counters = {field: sum(row.get(field, 0) for row in observed)
                    for field in ("cpu_ticks", "read_bytes", "write_bytes", "rchar", "wchar", "minor_faults", "major_faults")}
        counters["cpu_seconds"] = counters["cpu_ticks"] / self.tree.clock_ticks
        return dict(phases=phases, phase_interval_policy=PHASE_INTERVAL_POLICY, subject_observed_counters=counters,
                    sampled_peak_pss_swap_kib=max((sample["pss_swap_kib"] for sample in self.small), default=0),
                    sampled_peak_rss_kib=max((sample["rss_kib"] for sample in self.small), default=0),
                    sampling_scope="actual Core backends + reference and selected session-storage modules; Python/driver control overhead separately grouped",
                    full_tree=self.tree.totals())

    def close(self):
        self.log.close()


def cleanup(processes, tree):
    """Only identities discovered under our measured root; never kill by name."""
    tree.sample()
    for sig in (signal.SIGTERM, signal.SIGKILL):
        current = table()
        alive = [pid for pid, start in tree.owned.items() if pid != os.getpid()
                 and pid in current and current[pid]["start_ticks"] == start
                 and current[pid]["state"] not in ("Z", "X", "x")]
        for pid in sorted(alive, reverse=True):
            try:
                os.kill(pid, sig)
            except ProcessLookupError:
                pass
        deadline = time.monotonic() + 3
        for process in processes:
            try:
                process.wait(timeout=max(0, deadline - time.monotonic()))
            except subprocess.TimeoutExpired:
                pass
        if not alive:
            break
        time.sleep(0.05)
    current = table()
    survivors = [pid for pid, start in tree.owned.items() if pid != os.getpid() and pid in current
                 and current[pid]["start_ticks"] == start and current[pid]["state"] not in ("Z", "X", "x")]
    if survivors:
        raise RuntimeError(f"owned process identities survived cleanup: {survivors}")


def save_partial(case, metrics, error=None):
    value = metrics.summary()
    value.update(status="failed" if error else "measured", error=error)
    (case / "measurement.json").write_text(json.dumps(value, ensure_ascii=False, indent=2) + "\n")
    return value
