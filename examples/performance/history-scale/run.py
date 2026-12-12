#!/usr/bin/env python3
"""Synthetic per-session history scale: ten resumed HTTP backends or AgentControl peers."""
import argparse
import json
import os
from pathlib import Path
import subprocess
import sys
import traceback

from fixtures import HERE, prepare_case, prepare_fixtures, storage_executable, write_json
from journal import digest

ROOT = HERE.parents[2]


def run_verifier(args, case, command, prefix):
    from active import abort_unobserved_group, stderr_tail
    environment = dict(args.env)
    environment.pop("PROTEUS_MEMORY_TRACE", None)
    with (case / f"{prefix}.stdout.log").open("w") as output, (case / f"{prefix}.stderr.log").open("w") as error:
        process = subprocess.Popen(command, cwd=args.fixtures / "workspace", env=environment,
                                   stdout=output, stderr=error, start_new_session=True)
        try:
            process.wait(timeout=args.timeout)
        except BaseException:
            if process.returncode is None:
                abort_unobserved_group(process)
            raise
    if process.returncode:
        detail = stderr_tail(case / f"{prefix}.stderr.log", 3000)
        raise RuntimeError(f"{prefix} failed: {detail}")


def arguments():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--mode", choices=("resume-idle", "agent-control"), default="resume-idle")
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--module", type=Path, required=True)
    parser.add_argument("--storage", type=Path,
                        help="JSONL worker; defaults to proteus-session-storage-module beside --binary")
    parser.add_argument("--seeder", type=Path, required=True)
    parser.add_argument("--driver", type=Path, default=ROOT / "target/release/examples/multiagent_perf")
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--fixtures", "--seed-base", dest="fixtures", type=Path,
                        help="immutable shared fixtures/workspace for identical before/after seed bytes (default OUTPUT/fixtures)")
    parser.add_argument("--link-fixtures", action="store_true",
                        help="resume-idle only: hardlink immutable canonical inputs; still verify all bytes after the run")
    parser.add_argument("--messages", type=int, nargs="+", default=[5000, 50000], help="messages in EACH peer session")
    parser.add_argument("--model-history-rows", type=int,
                        help="opt-in synthetic tail compaction: preserve all display messages, retain this many model-history messages")
    parser.add_argument("--peers", type=int, default=10)
    parser.add_argument("--repeats", type=int, default=3)
    parser.add_argument("--rounds", type=int, default=3, help="active AgentControl turns per peer")
    parser.add_argument("--idle-seconds", type=float, default=10)
    parser.add_argument("--restart-head", choices=("observe", "require"),
                        help="resume-idle only: record synthetic JSONL display HEAD before each launch; "
                             "require an absent first HEAD and a source-bound published restart HEAD")
    parser.add_argument("--text-repeats", type=int, default=4)
    parser.add_argument("--seed-model-requests", type=int, default=0,
                        help="resume-idle only: typed auxiliary requests stored without adding display rows")
    parser.add_argument("--request-payload-kib", type=int, default=0,
                        help="synthetic System payload in EACH stored auxiliary request")
    parser.add_argument("--memory-trace", action="store_true",
                        help="enable phase JSONL for a Core built with memory-diagnostics; no automatic build")
    parser.add_argument("--payload-kib", type=int, default=32)
    parser.add_argument("--delay-ms", type=int, default=500)
    parser.add_argument("--interval", type=float, default=0.2)
    parser.add_argument("--timeout", type=float, default=600)
    parser.add_argument("--max-pss-mib", type=int, default=6144)
    args = parser.parse_args()
    if args.restart_head and args.mode != "resume-idle":
        parser.error("--restart-head is only supported for read-only resume-idle")
    if args.link_fixtures and args.mode != "resume-idle":
        parser.error("--link-fixtures is allowed only for read-only resume-idle")
    if not (0 <= args.seed_model_requests <= 128 and 0 <= args.request_payload_kib <= 8192
            and args.seed_model_requests * args.request_payload_kib <= 1024 * 1024):
        parser.error("stored requests must be 0..128, payload 0..8192 KiB, total extra payload <=1 GiB")
    if args.request_payload_kib and not args.seed_model_requests:
        parser.error("--request-payload-kib requires --seed-model-requests")
    if args.seed_model_requests and args.mode != "resume-idle":
        parser.error("stored auxiliary requests are a separate read-only seed; use resume-idle")
    if not 1 <= args.peers <= 10 or not 1 <= args.repeats <= 20 or not 1 <= args.rounds <= 20:
        parser.error("peers must be 1..10, repeats/rounds 1..20")
    if not args.messages or len(set(args.messages)) != len(args.messages) or not all(1 <= rows <= 50000 for rows in args.messages):
        parser.error("messages must be distinct counts in 1..50000")
    if args.model_history_rows is not None and not 1 <= args.model_history_rows <= min(args.messages):
        parser.error("model-history-rows must be 1..the smallest requested display message count")
    if not (1 <= args.text_repeats <= 8 and 1 <= args.payload_kib <= 128 and 1 <= args.delay_ms <= 5000):
        parser.error("fixture text/payload/delay outside bounded range")
    if not (0.05 <= args.interval <= 5 and 1 <= args.timeout <= 600 and 0 < args.idle_seconds <= 60 and 1 <= args.max_pss_mib <= 8192):
        parser.error("sampling interval, timeout, idle time or memory bound outside supported range")
    for name in ("binary", "module", "seeder") + (("driver",) if args.mode == "agent-control" else ()):
        path = getattr(args, name).resolve(strict=True)
        if not path.is_file() or not os.access(path, os.X_OK):
            parser.error(f"{name} must be an executable file: {path}")
        setattr(args, name, path)
    try:
        args.storage = storage_executable(args.binary, args.module, args.storage)
    except (OSError, ValueError) as error:
        parser.error(f"invalid --storage: {error}")
    args.output = args.output.resolve()
    args.fixtures = (args.fixtures or args.output / "fixtures").resolve()
    return args


def measurement_source_hashes(mode):
    # Hash the local code used to produce and verify this workload, not adjacent
    # offline analyzers/tests. The binary identities are recorded separately.
    names = ['run.py', 'fixtures.py', 'journal.py', 'verify.py', 'measurement.py',
             'active.py', 'launcher.py', '../common/proc_sampler.py']
    names += (['ui_probe.py', '../multi-agent/driver.rs'] if mode == 'agent-control'
              else ['resume_idle.py', 'display_head.py'])
    paths = sorted((HERE / name).resolve() for name in names)
    return {str(path.relative_to(ROOT)): digest(path) for path in paths}


def binary_generation(path):
    stat = path.stat()
    return stat.st_dev, stat.st_ino, stat.st_size, stat.st_mtime_ns, stat.st_ctime_ns


def verify_binary_generations(args, expected):
    # A byte-identical replacement still has different mapped pages. An old
    # executable can be reported by /proc as a deleted or renamed path.
    for name, generation in expected.items():
        if binary_generation(getattr(args, name)) != generation:
            raise RuntimeError(f"measured executable changed during benchmark: {name}")


def main():
    args = arguments()
    args.output.mkdir(parents=True, exist_ok=False)  # Never overwrite evidence.
    args.env = os.environ.copy()
    for key, directory in (("PROTEUS_CONFIG_HOME", "control-config"), ("PROTEUS_HOME", "control-home"),
                           ("XDG_CONFIG_HOME", "xdg/config"), ("XDG_DATA_HOME", "xdg/data"),
                           ("XDG_CACHE_HOME", "xdg/cache")):
        path = args.output / directory
        path.mkdir(parents=True)
        args.env[key] = str(path)
    args.env.update(NO_PROXY="localhost,127.0.0.1,::1", no_proxy="localhost,127.0.0.1,::1")
    # Only the measured runtime receives probes. Seed generation and cold UI
    # verification use their own subprocess environment without this variable.
    args.env.pop("PROTEUS_MEMORY_TRACE", None)
    if args.memory_trace:
        args.env["PROTEUS_MEMORY_TRACE"] = str(args.output / "memory-trace.jsonl")
    names = ["binary", "module", "storage", "seeder"] + (["driver"] if args.mode == "agent-control" else [])
    generations = {name: binary_generation(getattr(args, name)) for name in names}
    binaries = {name: dict(path=str(getattr(args, name)), sha256=digest(getattr(args, name))) for name in names}
    sources = measurement_source_hashes(args.mode)
    configuration = {key: str(value) if isinstance(value, Path) else value
                     for key, value in vars(args).items() if key != "env"}
    write_json(args.output / "invocation.json", dict(arguments=configuration, binaries=binaries, sources=sources,
               allocator_environment={key: args.env.get(key) for key in ("MALLOC_ARENA_MAX", "MALLOC_TRIM_THRESHOLD_", "GLIBC_TUNABLES")}))
    fixtures = prepare_fixtures(args, storage_record=binaries["storage"])
    results = []
    if args.mode == "resume-idle":
        from resume_idle import run
    else:
        from active import run
    for repeat in range(args.repeats):
        for rows in args.messages:
            case = args.output / f"messages-{rows}-peers-{args.peers}-repeat-{repeat}"
            result = dict(messages_per_session=rows, model_history_rows=args.model_history_rows or rows,
                          history_mode="compacted_tail" if args.model_history_rows is not None else "full",
                          peers=args.peers, repeat=repeat, mode=args.mode,
                          path=str(case), status="failed")
            result["instrumentation"] = "memory-trace" if args.memory_trace else "untraced"
            if args.mode == "resume-idle":
                result.update(text_repeats=args.text_repeats, seed_model_requests=args.seed_model_requests,
                              request_payload_kib=args.request_payload_kib)
            try:
                verify_binary_generations(args, generations)
                manifest = prepare_case(args, fixtures, case, rows)
                if args.mode == "agent-control" and args.model_history_rows is not None:
                    run_verifier(args, case, [sys.executable, str(HERE / "verify.py"), "preflight", str(case / "manifest.json"),
                                             str(case / "preflight.json")], "preflight")
                trace_path = args.output / "memory-trace.jsonl"
                if args.memory_trace:
                    offset = trace_path.stat().st_size if trace_path.exists() else 0
                measurement = run(args, case, manifest)
                run_verifier(args, case, [sys.executable, str(HERE / "verify.py"), "case", str(case / "manifest.json"),
                                         args.mode, str(case / "verification.json")], "verification")
                result["verification"] = json.loads((case / "verification.json").read_text())
                if args.memory_trace:
                    from measurement import memory_trace_receipt
                    ready = measurement["readiness"] if args.mode == "resume-idle" else None
                    result["trace_receipt"] = memory_trace_receipt(trace_path, offset, case, ready)
                verify_binary_generations(args, generations)
                result.update(status="passed", measurement=measurement)
            except Exception as error:
                case.mkdir(parents=True, exist_ok=True)
                (case / "failure.log").write_text(traceback.format_exc())
                result["error"] = repr(error)
                if (case / "measurement.json").exists():
                    result["measurement"] = json.loads((case / "measurement.json").read_text())
            write_json(case / "report.json", result)
            results.append(result)
            report = dict(status=("running" if len(results) < args.repeats * len(args.messages) else
                                  "passed" if all(item["status"] == "passed" for item in results) else "failed"),
                          mode=args.mode, model_history_rows=args.model_history_rows,
                          history_mode="compacted_tail" if args.model_history_rows is not None else "full",
                          binaries=binaries, sources=sources, fixtures=str(args.fixtures / "fixtures.json"),
                          scope=("Each session preserves the full requested durable display history and an explicitly compacted model-history tail; "
                                 if args.model_history_rows is not None else "Each session contains the full requested uncompacted model/display history; ") +
                                "OS caches are uncontrolled/warm. "
                                "resume-idle measures independent read-only HTTP Core backends; agent-control measures real spawn/wait/resume "
                                "with fake model and read_file. All active cases verify the journal and reopen history over HTTP after measurement; "
                                "compacted active cases also warm derived read caches in the untimed preflight. Sampled peaks/last-observed counters are lower bounds.",
                          runs=results)
            write_json(args.output / "report.json", report)
            print(json.dumps({key: result[key] for key in ("messages_per_session", "peers", "repeat", "mode", "status")}, ensure_ascii=False), flush=True)
    return 0 if all(result["status"] == "passed" for result in results) else 1


if __name__ == "__main__":
    raise SystemExit(main())
