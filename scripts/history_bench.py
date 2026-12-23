#!/usr/bin/env python3
"""Measure warm coding steps against hidden history. Linux, Python 3.11+, Forge."""

import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
from dataclasses import dataclass
import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import math
import os
from pathlib import Path
import platform
import queue
import select
import statistics
import subprocess
import sys
import tempfile
import threading
import time
import urllib.parse
import urllib.request

sys.dont_write_bytecode = True
import history_bench_probe as probe
from history_bench_seed import ANCHOR, HIDDEN, MIB, digest, encoded, require, seed, uid, verify_journal


SIZES = (0.5, 12, 31, 33, 90, 180)
WARMUP = 3
WINDOW = 200_000
PROMPT = "Read the benchmark fixture."
RESULT = "benchmark-read-ok"
FINAL = "benchmark-complete"
MODULES = {
    "storage": ("session-storage", "session_storage", "conversation"),
    "workflow": ("coding-workflow", "workflow", "coding.codex_loop"),
    "ocm": ("codex-context-preparation", "hook", "working_context"),
    "context": ("context-pack", "context", "simple"),
    "policy": ("policy-pack", "policy", "allow_all"),
    "files": ("file-tools", "tool", "file_tools"),
    "model": ("model-pack", "model", "fixture"),
}


def environment(root, folder):
    env = dict(PATH=f"{folder}:/usr/bin:/bin", LANG="C.UTF-8", TZ="UTC", TOKIO_WORKER_THREADS="2")
    for key in ("HOME", "PROTEUS_HOME", "PROTEUS_CONFIG_HOME", "TMPDIR", "XDG_CONFIG_HOME",
                "XDG_CACHE_HOME", "XDG_DATA_HOME", "XDG_STATE_HOME"):
        path = root / key.lower()
        path.mkdir(mode=0o700)
        env[key] = str(path)
    return env


def profile(paths, wire, port):
    components = {}
    for name, (_, slot, export) in MODULES.items():
        components[name] = dict(
            command=sys.executable,
            args=["-I", "-S", "-B", str(Path(probe.__file__).resolve()), wire.address, name, str(paths[name])],
            env_allowlist=["HOME", "PROTEUS_HOME", "TMPDIR", "TOKIO_WORKER_THREADS"],
            exports={slot: {export: {}}}, transport=dict(max_frame_bytes=128 * MIB),
        )
    components["storage"]["exports"]["session_storage"]["conversation"]["timeout_ms"] = 300_000
    model = dict(implementation="openai_compatible", base_url=f"http://127.0.0.1:{port}/v1",
                 api_key="fixture", max_input_tokens=WINDOW, request_max_retries=0)
    return dict(
        active_provider="fixture", providers=dict(fixture=dict(provider="fixture", model="fixture", stream=True)),
        components=components, tools=dict(enabled=["read_file"]), agent_control=dict(surface="none", roles=[]),
        modules=dict(workflow="coding.codex_loop", context="simple", session_storage="conversation",
                     policy="allow_all", hooks=["working_context"],
                     hook_events=dict(working_context=["before_context", "before_model"])),
        module_config=dict(model=dict(fixture=model), hook=dict(working_context=dict(target_tokens=100_000)),
                           workflow={"coding.codex_loop": dict(stream_max_retries=0)}),
        runtime=dict(model_timeout_ms=300_000, context_timeout_ms=300_000, workflow_timeout_ms=14_400_000),
    )


class FakeModel(BaseHTTPRequestHandler):
    """The real model adapter blocks here until the driver has measured the tree."""

    def log_message(self, *_):
        pass

    def reply(self, body, mime="application/json"):
        self.send_response(200)
        self.send_header("Content-Type", mime)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        self.reply(encoded(dict(data=[dict(id="fixture", object="model")], object="list")))

    def do_POST(self):
        length = int(self.headers["Content-Length"])
        if self.path != "/v1/responses" or not 0 < length < MIB:
            self.send_error(400, "unexpected path or unbounded model request")
            return
        data = self.rfile.read(length)
        self.server.arrivals.put((time.monotonic(), data))
        item = self.server.answers.get(timeout=300)
        if item is None:
            return
        response = dict(id="fixture-response", status="completed", output=[item])
        if usage := getattr(self.server, "fixture_usage", None):
            response["usage"] = usage
        if json.loads(data).get("stream"):
            events = [dict(type="response.output_item.done", output_index=0, item=item),
                      dict(type="response.completed", response=response)]
            self.reply(b"".join(b"data: " + encoded(e) + b"\n\n" for e in events), "text/event-stream")
        else:
            self.reply(encoded(response))


def next_call(index):
    return dict(type="function_call", name="read_file", call_id=f"call_{index:05d}",
                arguments='{"path":"fixture.txt"}')


def final_answer():
    return dict(type="message", role="assistant", phase="final_answer",
                content=[dict(type="output_text", text=FINAL)])


def request(origin, token, endpoint, body):
    req = urllib.request.Request(origin + endpoint, data=encoded(body),
                                 headers={"Authorization": "Bearer " + token, "Content-Type": "application/json"})
    timeout = 14_400 if endpoint == "/send" else 300
    with urllib.request.build_opener(urllib.request.ProxyHandler({})).open(req, timeout=timeout) as response:
        return json.load(response)


@contextmanager
def backend(paths, root, env, workspace, session, model):
    with probe.Wire(root) as wire, core(paths, root, env, workspace, session, wire, model.server_port) as server:
        if "desktop" not in paths:
            yield server
            return
        import history_bench_desktop as ui
        start = time.monotonic()
        with ui.attach(paths["desktop"], root, env, workspace, server) as desktop:
            server.desktop = desktop
            snapshot = server.sample()
            server.opened = dict(snapshot, startup_resume_ms=server.opened["startup_resume_ms"],
                                 desktop_startup_ms=(time.monotonic() - start) * 1000,
                                 desktop_stages_ms=dict(desktop.stages), wire_bytes=dict(wire.snapshot()))
            yield server


@dataclass
class Server:
    pid: int
    origin: str
    token: str
    wire: probe.Wire
    opened: dict
    desktop: object = None

    def post(self, path, **body):
        return request(self.origin, self.token, path, body)

    def sample(self):
        return self.desktop.sample(self.pid) if self.desktop else probe.sample(self.pid)

    def phase(self, start, previous):
        elapsed = (time.monotonic() - start) * 1000
        stats = self.sample()
        delta = self.wire.snapshot() - previous
        return dict(stats, ms=elapsed, wire_bytes=dict(delta), ipc_bytes=sum(delta.values()))


CORE_READY_TIMEOUT = 300
CORE_READY_LIMIT = 64 * 1024


def read_core_ready(stream):
    # Readiness is a single newline-terminated stdout frame. Polling only the
    # first byte and then using readline() leaves partial frames unbounded.
    fd = stream.fileno()
    poller = select.poll()
    poller.register(fd, select.POLLIN)
    deadline = time.monotonic() + CORE_READY_TIMEOUT
    frame = bytearray()
    while len(frame) < CORE_READY_LIMIT:
        left = deadline - time.monotonic()
        if left <= 0 or not poller.poll(math.ceil(left * 1000)):
            raise TimeoutError("Core readiness timeout")
        chunk = os.read(fd, min(4096, CORE_READY_LIMIT - len(frame)))
        if not chunk:
            if frame:
                raise ValueError("Core exited before completing readiness")
            raise ValueError("Core exited before readiness")
        newline = chunk.find(b"\n")
        if newline >= 0:
            frame.extend(chunk[:newline + 1])
            return frame
        frame.extend(chunk)
    raise ValueError("Core readiness frame is too large")


@contextmanager
def core(paths, root, env, workspace, session, wire, port):
    token = uid()
    config = root / "bench.json"
    config.write_bytes(encoded(profile(paths, wire, port)))
    args = [paths["core"], "--config", config, "--cwd", workspace, "--resume-session", session,
            "server", "http", "--port", "0", "--token", token, "--ready-stdout"]
    start = time.monotonic()
    if os.getenv("PROTEUS_HISTORY_TRACE") == "1":
        env = dict(env, PROTEUS_HISTORY_TRACE="1")
    proc = subprocess.Popen(args, cwd=workspace, stdout=subprocess.PIPE, env=env, start_new_session=True)
    try:
        line = read_core_ready(proc.stdout)
        opened = dict(startup_resume_ms=(time.monotonic() - start) * 1000, wire_bytes=dict(wire.snapshot()),
                      **probe.sample(proc.pid))
        server = Server(proc.pid, json.loads(line)["origin"], token, wire, opened)
        yield server
        server.post("/shutdown")
        require(proc.wait(timeout=30) == 0, "Core shutdown failed")
    finally:
        if proc.poll() is None:
            proc.kill()
            proc.wait()
        proc.stdout.close()


def await_request(model, pending):
    deadline = time.monotonic() + 300
    while time.monotonic() < deadline:
        try:
            return model.arrivals.get(timeout=0.1)
        except queue.Empty:
            if pending.done():
                raise ValueError(f"turn ended before model request: {str(pending.result())[:1000]}")
    raise TimeoutError("model request did not arrive within 300 s")


def projected_output(folder, output, pairs, index=None):
    # The warm fixture contains only recent, successful, ASCII read_file
    # results. Old bundles send them whole; excerpt-aware bundles must also
    # publish a recoverable original. verify_journal still checks the full text.
    if not pairs or len(output) <= 24 * 1024:
        return output
    meter = json.loads((folder / "meter.json").read_bytes())
    if "excerptedResults" not in meter:
        return output
    # A sequential reread keeps the earlier excerpt and returns the next
    # result whole. Check the alternation independently of the meter, even
    # after hiding the older pair and reopening the conversation.
    reread = index is not None and "recoveredRead" in meter and len(output) <= 32_000
    full = [reread and (index - pairs + offset) % 2 == 1 for offset in range(pairs)]
    require(meter["excerptedResults"] == pairs - sum(full), "missing recent read_file excerpt")
    if reread:
        require(meter["recoveredRead"] == (pairs == 2 and full[-1]), "wrong read recovery")
    body = output.encode("ascii")
    key = digest(b"proteus/ocm/output-v1\0" + body)[:24]
    archive = f"archive/blocks/{key}.txt"
    require((folder / archive).read_bytes() == body, "incorrect archived read_file result")
    short = f"{output[:8192]}\n[OCM: middle omitted; original $PROTEUS_CONTEXT/{archive}]\n{output[-8192:]}"
    return tuple(output if whole else short for whole in full) if reread else short


def visible(data, index, recovered, session_id, output):
    require(HIDDEN.encode() not in data and ANCHOR.encode() in data and PROMPT.encode() in data,
            "hidden text escaped, or visible anchor/prompt missing")
    request = json.loads(data)
    metadata = request["client_metadata"]
    require(metadata["session_id"] == session_id, "model received another session")
    for key in ("thread_id", "turn_id", "session_id"):
        metadata.pop(key)
    if request.get("prompt_cache_key") == f"proteus:session:{session_id}":
        request.pop("prompt_cache_key")
    # Keep actual call IDs when comparing the same step across different sizes.
    provider_hash = digest(encoded(request))
    items = request["input"]
    require(b"Working context:" in data and items[1]["content"][0]["text"] == ANCHOR
            and items[2]["content"][0]["text"] == PROMPT, "incorrect visible prefix")
    count = 1 if recovered else min(2, index)
    pairs = items[3:3 + 2 * count]
    require(len(items) == 3 + 2 * count + 2 * recovered, "unexpected visible messages")
    if recovered:
        require(items[-2]["content"][0]["text"].startswith("<turn_aborted>") and items[-1] == items[2],
                "missing interruption marker or prompt after restart")
    for offset, (call, result) in enumerate(zip(pairs[::2], pairs[1::2])):
        expected = next_call(index - count + offset)
        body = output[offset] if isinstance(output, tuple) else output
        require(call == expected and result == dict(type="function_call_output", call_id=expected["call_id"],
                                                   output=body), "visible call/result mismatch")
        call["call_id"] = result["call_id"] = f"pair_{offset}"
    if isinstance(output, tuple) and count == 2:
        # Normalize only the position of the two already verified bodies.
        # provider_sha256 above still compares exact bytes across history sizes.
        items[4]["output"], items[6]["output"] = sorted(output, key=len)
    return dict(provider_bytes=len(data), provider_items=len(items), provider_sha256=provider_hash,
                visible_sha256=digest(encoded(request)))


def project(folder, ids, index):
    meter = json.loads((folder / "meter.json").read_bytes())
    require(meter["excluded"] == len(ids) + max(0, index - 2) and not meter["editRejected"]
            and meter["windowTokens"] == WINDOW, f"OCM did not project expected blocks at {index}: {meter}")
    with (folder / "index.jsonl").open() as stream:
        blocks = [json.loads(line)["id"] for line in stream]
    require(blocks[:len(ids)] == ids and len(blocks) == len(ids) + max(0, index - 1),
            "unexpected published OCM block order")
    # Current, not-yet-settled tool result is ineligible. Exclude every
    # published block, so the following request sees just the last two pairs.
    draft = folder / "work/memory.json"
    memory = json.loads(draft.read_bytes())
    if blocks != memory["exclude"]:
        temp = draft.with_suffix(".tmp")
        temp.write_bytes(encoded(dict(memory, exclude=blocks)))
        temp.replace(draft)


def summary(rows):
    result = {}
    keys = ["pss_kib", "swap_pss_kib", "pss_swap_kib", "ipc_bytes", "step_ms", "cpu_ms",
            "storage_other_rchar", "read_bytes", "provider_bytes"]
    if "desktop_pid" in rows[0]:
        keys += ["core_tree_kib", "desktop_tree_kib"]
    for key in keys:
        values = sorted(r[key] for r in rows)
        result[key] = dict(median=statistics.median(values), p95=values[math.ceil(0.95 * len(values)) - 1])
    return result


def compare(cases):
    reference = None
    for label, case in cases.items():
        series = [case["first"], *case["warmup"], *case["rows"], case["recovered_request"]]
        keys = [(r["provider_bytes"], r["provider_sha256"]) for r in series]
        if reference is None:
            reference = keys
        require(keys == reference, f"provider context differs for {label} MiB")
    if not {"90", "180"} <= cases.keys():
        return dict(status="not_run", reason="requires both 90 and 180 MiB")
    ratios = {}
    metrics = ["pss_kib", "pss_swap_kib", "ipc_bytes"]
    if "core_tree_kib" in cases["90"]["summary"]:
        metrics.append("core_tree_kib")
    for name in metrics:
        low, high = (cases[size]["summary"][name]["median"] for size in ("90", "180"))
        require(low > 0 and high > 0, f"missing metric {name}")
        ratios[name] = high / low
    failures = [k for k, ratio in ratios.items() if ratio > 1.10]
    # A rare retransmit or an archive scan can be invisible in both medians.
    # These are upper bounds for the fixed, tiny workload, not RPC limits.
    outliers = {}
    for size in ("90", "180"):
        case = cases[size]
        for key in ("ipc_bytes", "storage_other_rchar"):
            steps = [row["step"] for row in case["rows"] if row[key] >= case["hidden_bytes"]]
            if steps:
                outliers[f"{size}:{key}"] = steps
    return dict(status="fail" if failures or outliers else "pass", limit=1.10, median_180_over_90=ratios,
                failures=failures, archive_sized_steps=outliers, samples=len(cases["90"]["rows"]))


def measure(server, model, pool, descriptor, folder, ids, paths, steps, output):
    session = descriptor["local_path"]
    expected = sorted(p.resolve().name for name, p in paths.items() if name != "desktop")
    previous = server.wire.snapshot()
    sent = time.monotonic()
    pending = pool.submit(server.post, "/send", id="bench", session_dir=session, text=PROMPT)
    rows, warmup = [], []
    for index in range(WARMUP + steps + 1):
        arrived, data = await_request(model, pending)
        snapshot = server.sample()
        current = server.wire.snapshot()
        check = visible(data, index, False, descriptor["session"]["session_id"],
                        projected_output(folder, output, min(2, index), index))
        project(folder, ids, index)
        delta = current - previous
        if index <= WARMUP:
            warmup.append(dict(check, **snapshot, step_ms=(arrived - sent) * 1000,
                               wire_bytes=dict(delta), ipc_bytes=sum(delta.values())))
        else:
            actual = sorted(p["exe"] for p in snapshot["processes"].values() if not p.get("desktop_tree"))
            require(actual == expected, f"unexpected Core process tree: {actual}")
            row = probe.interval(before, snapshot, delta, arrived - sent)
            rows.append(dict(row, **check, step=index - WARMUP))
            require(check["visible_sha256"] == warmup[-1]["visible_sha256"],
                    f"visible context changed at step {index}")
            if len(rows) == 1 or len(rows) % 10 == 0:
                print(f"  {len(rows)}/{steps}: {row['pss_swap_kib']/1024:.1f} MiB, "
                      f"{row['ipc_bytes']:,} B IPC, {row['step_ms']:.1f} ms", file=sys.stderr)
        if index == WARMUP + steps:
            break
        previous, before = current, snapshot
        sent = time.monotonic()
        model.answers.put(next_call(index))

    start = time.monotonic()
    path = "/cancel?" + urllib.parse.urlencode(dict(session_dir=session))
    cancel = server.post(path, id="stop", target_id="bench")
    require(cancel["ok"], f"cancel rejected: {cancel}")
    reply = pending.result(timeout=300)
    model.answers.put(None)
    require(not reply["ok"] and "cancel" in str(reply["error"]).lower(), f"turn was not cancelled: {reply}")
    return dict(open=server.opened, first=warmup[0], warmup=warmup[1:], rows=rows,
                cancel=server.phase(start, current), summary=summary(rows))


def recover(server, model, pool, descriptor, folder, args):
    previous = server.wire.snapshot()
    start = time.monotonic()
    pending = pool.submit(server.post, "/send", id="after", session_dir=descriptor["local_path"], text=PROMPT)
    arrived, data = await_request(model, pending)
    stats = server.phase(start, previous)
    check = visible(data, args.steps + WARMUP, True, descriptor["session"]["session_id"],
                    projected_output(folder, args.output, 1, args.steps + WARMUP))
    info = dict(reopen=server.opened, recovered_request=dict(stats, **check, step_ms=(arrived - start) * 1000))
    previous = server.wire.snapshot()
    start = time.monotonic()
    model.answers.put(final_answer())
    reply = pending.result(timeout=300)
    require(reply["ok"] and reply["output"]["text"] == FINAL, f"completion failed: {reply}")
    finished = time.monotonic()
    info["completion"] = server.phase(start, previous)
    if not args.no_idle:
        for seconds in (20, 60):
            time.sleep(max(0, finished + seconds - time.monotonic()))
            info[f"idle_{seconds}s"] = server.sample()
    return info


def run_case(root, paths, args, size):
    workspace = root / "work"
    workspace.mkdir()
    (workspace / "fixture.txt").write_text(args.output, encoding="ascii")
    env = environment(root, paths["core"].parent)
    start = time.monotonic()
    storage = paths["storage"]
    descriptor, folder, ids, records, info = seed(storage, env, workspace, int(size * MIB), args.mixed,
                                                 args.display_tail, getattr(args, "tool_groups", None))
    session = descriptor["local_path"]
    info["seed_s"] = time.monotonic() - start
    with ThreadingHTTPServer(("127.0.0.1", 0), FakeModel) as model, ThreadPoolExecutor(1) as pool:
        model.arrivals, model.answers = queue.Queue(), queue.Queue()
        thread = threading.Thread(target=model.serve_forever, daemon=True)
        thread.start()
        try:
            with backend(paths, root, env, workspace, session, model) as server:
                info.update(measure(server, model, pool, descriptor, folder, ids, paths, args.steps, args.output))
            with backend(paths, root, env, workspace, session, model) as server:
                info.update(recover(server, model, pool, descriptor, folder, args))
        finally:
            model.answers.put(None)
            model.shutdown()
            thread.join()
    expected = [next_call(i)["call_id"] for i in range(args.steps + WARMUP)]
    info["journal"] = verify_journal(storage, env, workspace, descriptor, records, expected, args.output)
    return dict(info, total_s=time.monotonic() - start)


def save(path, report):
    # Keep completed smaller cases even if the next one fails or is stopped.
    with tempfile.NamedTemporaryFile(dir=path.parent, delete=False, mode="w") as target:
        json.dump(report, target, indent=2)
        target.write("\n")
    os.replace(target.name, path)


def main():
    default = Path(__file__).resolve().parents[2] / "Proteus-desktop/build/Proteus-Forge/bin"
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin-dir", type=Path, default=default, help="Forge bin directory or portable bundle root")
    parser.add_argument("--sizes", nargs="+", type=float, choices=SIZES, help="MiB; 90 and 180 enable the gate")
    parser.add_argument("--steps", type=int, help="warm steps per size (default 100)")
    parser.add_argument("--result-bytes", type=int, help="bytes in each new read_file result (1–32768)")
    shape = parser.add_mutually_exclusive_group()
    shape.add_argument("--mixed", action="store_true", help="4096 short messages + 64 large tool results")
    shape.add_argument("--tool-groups", type=int, choices=(64, 6400),
                       help="spread hidden bytes over this many reasoning + call + result groups")
    parser.add_argument("--smoke", action="store_true", help="default to 0.5 MiB, 3 steps and no idle")
    parser.add_argument("--desktop", action="store_true", help="attach native Desktop in private Weston/Xwayland")
    parser.add_argument("--desktop-fixed-tail", action="store_true",
                        help="use a constant short transcript tail with --desktop")
    parser.add_argument("--no-idle", action="store_true", help="skip 20/60 s idle samples")
    parser.add_argument("--work-dir", type=Path, help="parent of temporary profiles; prefer disk over tmpfs")
    parser.add_argument("--out", type=Path, help="JSON report (default stdout)")
    args = parser.parse_args()
    args.output = RESULT
    if args.result_bytes is not None:
        if not 1 <= args.result_bytes <= 32768:
            parser.error("--result-bytes must be in 1..32768")
        args.output = (RESULT + ":").ljust(args.result_bytes, "x")[:args.result_bytes]
    if args.desktop_fixed_tail and not args.desktop:
        parser.error("--desktop-fixed-tail requires --desktop")
    args.display_tail = 0
    require(os.getenv("PROTEUS_FORGE_VERSION"), "run with ./scripts/with-forge python3 scripts/history_bench.py")
    args.sizes = args.sizes or ([0.5] if args.smoke else SIZES)
    args.steps = args.steps if args.steps is not None else (3 if args.smoke else 100)
    args.no_idle |= args.smoke
    require(args.steps > 0 and len(set(args.sizes)) == len(args.sizes), "need positive steps and unique sizes")
    folder = args.bin_dir.resolve(strict=True)
    if (folder / "bin/proteus").is_file():
        folder /= "bin"
    paths = {k: folder / f"proteus-{v[0]}-module" for k, v in MODULES.items()}
    paths["core"] = folder / "proteus"
    report = dict(forge=os.environ["PROTEUS_FORGE_VERSION"], bin_dir=str(folder), sha256={},
                  kernel=platform.release(), machine=platform.machine(), python=platform.python_version(),
                  sizes_mib=args.sizes, steps=args.steps, warmup=WARMUP, mixed=args.mixed,
                  result_bytes=len(args.output), tool_groups=args.tool_groups,
                  window_tokens=WINDOW, idle=not args.no_idle, tokio_workers=2, parallel_turns=1,
                  scope="Core and component processes, no UI", ui_budget_300_mib="not_measured",
                   history_trace=os.getenv("PROTEUS_HISTORY_TRACE") == "1", status="incomplete", cases={})
    if args.desktop:
        import history_bench_desktop as ui
        paths["desktop"] = ui.native_binary(folder)
        args.display_tail = ui.FIXED_TAIL if args.desktop_fixed_tail else 0
        report.update(scope="Core + attached Desktop, both including descendants", ui_budget_300_mib="incomplete",
                      desktop=dict(backend="Weston headless / Xwayland", renderer="software", geometry=ui.GEOMETRY,
                                   settle_ms=ui.SETTLE_MS, startup_settle_ms=ui.STARTUP_SETTLE_MS,
                                   fixed_tail_rows=args.display_tail))
    manifest = folder.parent / "share/release-sources.json"
    if manifest.is_file():
        metadata = json.loads(manifest.read_bytes())
        report["bundle_sources"] = metadata.get("sources")
        report["bundle_build"] = metadata.get("build_environment")
    for name, path in paths.items():
        with path.open("rb") as source:
            report["sha256"][name] = hashlib.file_digest(source, "sha256").hexdigest()
    if args.out:
        require(not args.out.exists(), f"output exists: {args.out}; choose a new path")
        save(args.out, report)
    for size in args.sizes:
        print(f"Starting {size:g} MiB ({args.steps} steps)", file=sys.stderr, flush=True)
        available = probe.available_mib()
        with tempfile.TemporaryDirectory(prefix="history-", dir=args.work_dir) as tmp:
            case = run_case(Path(tmp).resolve(), paths, args, size)
        case["mem_available_mib_at_start"] = available
        report["cases"][f"{size:g}"] = case
        if args.out:
            save(args.out, report)
        print(f"  {case['total_s']:.1f} s, median/p95: {case['summary']}", file=sys.stderr, flush=True)
    report["gate"] = compare(report["cases"])
    for name, path in paths.items():
        with path.open("rb") as source:
            require(hashlib.file_digest(source, "sha256").hexdigest() == report["sha256"][name],
                    f"binary changed during benchmark: {name}")
    if args.desktop:
        report["ui_budget_300_mib"] = ui.budget(report["cases"])
        print("Desktop + Core budget:", report["ui_budget_300_mib"], file=sys.stderr)
    report["status"] = "complete"
    if args.out:
        save(args.out, report)
    else:
        print(json.dumps(report, indent=2))
    print("90 -> 180 MiB:", report["gate"], file=sys.stderr)
    over_budget = args.desktop and report["ui_budget_300_mib"]["status"] == "fail"
    return int(report["gate"]["status"] == "fail" or over_budget)


if __name__ == "__main__":
    sys.exit(main())
