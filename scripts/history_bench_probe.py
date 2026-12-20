"""Linux stdio wire counters and synchronous /proc samples for history_bench."""

import collections
import os
from pathlib import Path
import socket
import sys
import threading
import time


def launch(address, name, executable):
    # Pass both relay pairs to the *driver*, then become the actual worker.
    # Neither a Python relay nor a duplicate copy of the JSON lives in the tree.
    incoming, send = os.pipe()
    receive, outgoing = os.pipe()
    with socket.socket(socket.AF_UNIX) as control:
        control.connect(address)
        socket.send_fds(control, [name.encode()], [0, send, receive, 1])
    os.dup2(incoming, 0)
    os.dup2(outgoing, 1)
    os.execv(executable, [executable])


if __name__ == "__main__":
    launch(*sys.argv[1:])


class Wire:
    def __init__(self, root):
        self.address = str(root / "wire.sock")
        self.listener = socket.socket(socket.AF_UNIX)
        self.total = collections.Counter()
        self.lock = threading.Lock()
        self.error = None
        self.thread = threading.Thread(target=self.accept, daemon=True)

    def __enter__(self):
        self.listener.bind(self.address)
        self.listener.listen()
        self.thread.start()
        return self

    def __exit__(self, *_):
        self.listener.shutdown(socket.SHUT_RDWR)
        self.listener.close()
        self.thread.join()
        Path(self.address).unlink()

    def accept(self):
        while True:
            try:
                conn, _ = self.listener.accept()
            except OSError:
                return
            with conn:
                name, fds, _, _ = socket.recv_fds(conn, 128, 4)
                if len(fds) != 4:
                    self.error = ValueError("missing module pipe descriptors")
                    return
                for direction, src, dest in (("in", *fds[:2]), ("out", *fds[2:])):
                    key = f"{name.decode()}_{direction}"
                    threading.Thread(target=self.copy, args=(key, src, dest), daemon=True).start()

    def copy(self, key, src, dest):
        try:
            while n := os.splice(src, dest, 1024 * 1024):
                with self.lock:
                    self.total[key] += n
        except BrokenPipeError:
            pass  # The receiving process exited, e.g. after cancellation.
        except OSError as exc:
            self.error = exc
        finally:
            os.close(src)
            os.close(dest)

    def snapshot(self):
        if self.error:
            raise self.error
        with self.lock:
            return self.total.copy()


def tree(pid):
    pending = {pid}
    seen = set()
    while pending:
        current = pending.pop()
        seen.add(current)
        proc = Path(f"/proc/{current}")
        yield proc
        for path in (proc / "task").glob("*/children"):
            try:
                pending.update(set(map(int, path.read_text().split())) - seen)
            except FileNotFoundError:  # Thread exit, not a missing process sample.
                pass


def counters(path):
    return {key.rstrip(":"): int(n) for key, n, *_ in
            (line.split() for line in path.read_text().splitlines()) if n.isdigit()}


def available_mib():
    return counters(Path("/proc/meminfo"))["MemAvailable"] // 1024


def sample(pid):
    start = time.monotonic()
    processes = {}
    for proc in tree(pid):
        try:
            name = (proc / "exe").readlink().name
            mem = counters(proc / "smaps_rollup")
            io = counters(proc / "io")
            stat = (proc / "stat").read_text().rsplit(")", 1)[1].split()
        except (FileNotFoundError, ProcessLookupError):
            continue
        processes[proc.name] = dict(exe=name, pss_kib=mem["Pss"], swap_pss_kib=mem["SwapPss"],
                                    read_bytes=io["read_bytes"], rchar=io["rchar"],
                                    cpu_ticks=int(stat[11]) + int(stat[12]))
    if str(pid) not in processes:
        raise RuntimeError("Core exited before /proc sample")
    totals = {k: sum(row[k] for row in processes.values()) for k in ("pss_kib", "swap_pss_kib")}
    return dict(**totals, pss_swap_kib=sum(totals.values()), processes=processes,
                sample_ms=round((time.monotonic() - start) * 1000, 3))


def interval(before, after, wire_delta, elapsed):
    old, new = before["processes"], after["processes"]
    if old.keys() != new.keys() or any(old[p]["exe"] != new[p]["exe"] for p in old):
        raise ValueError("worker set changed during measured step")

    def delta(key, suffix=""):
        return sum(row[key] - old[p][key] for p, row in new.items() if row["exe"].endswith(suffix))

    for worker in ("workflow", "ocm", "model", "storage", "files"):
        if not all(wire_delta[f"{worker}_{direction}"] > 0 for direction in ("in", "out")):
            raise ValueError(f"missing measured {worker} traffic")
    return dict(after, wire_bytes=dict(wire_delta), ipc_bytes=sum(wire_delta.values()),
                step_ms=round(elapsed * 1000, 3), read_bytes=delta("read_bytes"),
                storage_other_rchar=delta("rchar", "session-storage-module") - wire_delta["storage_in"],
                cpu_ms=1000 * delta("cpu_ticks") / os.sysconf("SC_CLK_TCK"))
