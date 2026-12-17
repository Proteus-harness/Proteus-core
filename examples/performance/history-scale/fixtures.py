"""Typed fixture preparation and isolated per-run copies; never production data."""
import json
import os
import re
from pathlib import Path
import shutil
import subprocess
import sys

from journal import canonical_paths, digest, require_canonical_file_set

HERE = Path(__file__).resolve().parent


def display_entry(seed, rows):
    return dict(session_id=seed["session_id"], tail=seed["tail"], rows=rows,
                seed_compacted=seed.get("seed_compaction") is not None)


def snapshot_rows(snapshot):
    """Read the visible suffix and preceding row count used by every SSE reader."""
    rows = snapshot["transcript"]
    cursor = snapshot.get("history")
    if not isinstance(rows, list):
        raise ValueError("invalid HTTP snapshot transcript array")
    if cursor is None:
        return rows, 0  # Full-history snapshots may omit the cursor.
    if not isinstance(cursor, dict):
        raise ValueError("invalid HTTP snapshot history cursor")
    before = cursor.get("before", 0)
    if type(before) is not int or before < 0:
        raise ValueError("invalid HTTP snapshot offset")
    return rows, before


def check_snapshot(snapshot, entry):
    if snapshot["session_id"] != entry["session_id"]:
        raise ValueError("HTTP snapshot resumed the wrong seeded session")
    transcript, before = snapshot_rows(snapshot)
    compacted = entry.get("seed_compacted", False)
    if before + len(transcript) != entry["rows"] + int(compacted):
        raise ValueError("HTTP history cursor + visible rows does not match seeded count")
    tail = transcript[-50:]
    expected = entry["tail"]
    if compacted:
        if (not tail or "message_id" not in tail[-1] or tail[-1]["message_id"] is not None
                or tail[-1].get("role") != "system" or tail[-1].get("text") != "Контекст автоматически сжат"):
            raise ValueError("HTTP snapshot missing the seeded compaction notice")
        tail, expected = tail[:-1], expected[-49:]
    actual = [dict(message_id=message["message_id"], text=message["text"]) for message in tail]
    if actual != expected:
        raise ValueError("HTTP snapshot tail changed seeded message IDs/text")
    return dict(session_id=snapshot["session_id"], visible_messages=len(transcript),
                history_before=before, total_messages=before + len(transcript), tail_matched=True)


def write_json(path, value):
    Path(path).write_text(json.dumps(value, ensure_ascii=False, indent=2) + "\n")


def storage_executable(binary, module, storage):
    candidate = (storage or binary.with_name("proteus-journal-fixture")).resolve(strict=True)
    if not candidate.is_file() or not os.access(candidate, os.X_OK):
        raise ValueError("storage must be an executable file")
    if candidate in (binary, module):
        raise ValueError("storage must resolve to a different executable than binary and module")
    return candidate


def prepare_fixtures(args, *, storage_record=None):
    root = args.fixtures
    path = root / "fixtures.json"
    spec = dict(version=1, messages=args.messages, peers=args.peers, text_repeats=args.text_repeats,
                payload_kib=args.payload_kib, model_history_rows=args.model_history_rows,
                seed_model_requests=args.seed_model_requests, request_payload_kib=args.request_payload_kib)
    if path.is_file():
        manifest = json.loads(path.read_text())
        # Previously generated uncompacted fixtures had no optional tail field.
        # An omitted field means precisely the unchanged full-history scenario.
        existing_spec = dict(manifest["spec"])
        existing_spec.setdefault("model_history_rows", None)
        existing_spec.setdefault("seed_model_requests", 0)
        existing_spec.setdefault("request_payload_kib", 0)
        if existing_spec != spec:
            raise ValueError("existing fixture specification differs; choose another --fixtures directory")
        if Path(manifest["workspace"]).resolve() != root / "workspace" or digest(root / "workspace/payload.txt") != manifest["payload_sha256"]:
            raise ValueError("shared synthetic workspace/payload changed")
        for item in manifest["sessions"]:
            session = Path(item["session_dir"])
            require_canonical_file_set(session, item["canonical_files"])
            for relative, sha in item["canonical_files"].items():
                if digest(session / relative) != sha:
                    raise ValueError("immutable source fixture changed")
        return manifest
    if storage_record is None:
        storage_record = dict(path=str(args.storage), sha256=digest(args.storage))
    root.mkdir(parents=True, exist_ok=False)
    workspace = root / "workspace"
    workspace.mkdir()
    size = args.payload_kib * 1024
    pattern = "0123456789abcdef"
    repeats = (size + len(pattern) - 1) // len(pattern)
    (workspace / "payload.txt").write_text(("SYNTHETIC_PAYLOAD_" + pattern * repeats)[:size])
    (workspace / "AGENTS.md").write_text("Synthetic local resource benchmark.\n")
    sessions = []
    for rows in args.messages:
        for peer in range(args.peers):
            config_root = root / f"messages-{rows}" / f"peer-{peer}" / "config"
            config_root.mkdir(parents=True)
            command = [str(args.seeder), str(config_root), str(workspace), str(rows), str(args.text_repeats)]
            if args.model_history_rows is not None:
                command.append(str(args.model_history_rows))
            if args.seed_model_requests:
                command += ["--model-request-repeats", str(args.seed_model_requests),
                            "--request-payload-kib", str(args.request_payload_kib)]
            environment = dict(args.env)
            environment.pop("PROTEUS_MEMORY_TRACE", None)
            seeded = subprocess.run(command,
                                    check=True, capture_output=True, text=True, timeout=args.timeout,
                                    env={**environment, "PROTEUS_TEST_SESSION_STORAGE_MODULE": str(args.storage)})
            (config_root.parent / "seeder.stdout.json").write_text(seeded.stdout)
            (config_root.parent / "seeder.stderr.log").write_text(seeded.stderr)
            info = json.loads(seeded.stdout)
            session = Path(info["session_dir"]).resolve(strict=True)
            if (info["rows"] != rows or not session.is_relative_to(config_root / "sessions")
                    or (args.model_history_rows is not None and info.get("model_history_rows") != args.model_history_rows)):
                raise ValueError("typed seeder returned an unexpected session path/count")
            summary_path = config_root.parent / "seed.json"
            verify_command = [sys.executable, str(HERE / "verify.py"), "seed", str(session),
                              str(rows), str(args.text_repeats), str(summary_path)]
            if args.model_history_rows is not None:
                verify_command += ["--model-history-rows", str(args.model_history_rows)]
            if args.seed_model_requests:
                verify_command += ["--seed-model-requests", str(args.seed_model_requests),
                                   "--request-payload-kib", str(args.request_payload_kib)]
            subprocess.run(verify_command,
                           check=True, capture_output=True, text=True, timeout=args.timeout, env=environment)
            canonical = {str(relative): digest(session / relative) for relative in canonical_paths(session)}
            sessions.append(dict(messages=rows, peer=peer, session_dir=str(session),
                                 relative_session=str(session.relative_to(config_root)),
                                 seed_summary=str(summary_path), canonical_files=canonical))
    manifest = dict(spec=spec, workspace=str(workspace), sessions=sessions,
                    seeder=dict(path=str(args.seeder), sha256=digest(args.seeder)),
                    seed_storage=storage_record,
                    payload_sha256=digest(workspace / "payload.txt"))
    write_json(path, manifest)
    return manifest


def profile(module, delay_ms, storage):
    # Intentionally no compactor: its model-window clamp would shrink the corpus.
    # Fake accepts oversized context; this is not a real-provider context test.
    command = json.dumps(str(module))
    storage_command = json.dumps(str(storage), ensure_ascii=False).replace("\x7f", r"\u007f")
    return f'''active_provider = "fake"
[providers.fake]
provider = "fake"
model = "fake-tool-model"
stream = true
[modules]
workflow = "coding.codex_loop"
context = "codex_context"
policy = "allow_all"
session_storage = "jsonl"
hooks = []
[components.session-storage]
command = {storage_command}
transport.max_frame_bytes = 134217728
[components.session-storage.exports.session_storage.jsonl]
[components.reference-model]
command = {command}
[components.reference-model.exports.model.fake]
[components.reference-workflow]
command = {command}
[components.reference-workflow.exports.workflow."coding.codex_loop"]
[components.reference-context]
command = {command}
[components.reference-context.exports.context.codex_context]
[components.reference-capabilities]
command = {command}
[components.reference-capabilities.exports.policy.allow_all]
[components.reference-capabilities.exports.tool.file_tools]
[module_config.model.fake]
implementation = "fake"
stream_delay_ms = {delay_ms}
[module_config.context.codex_context]
providers = ["environment"]
max_context_bytes = 60000
[tools]
enabled = ["read_file"]
[agent_control]
surface = "none"
roles = []
[event_log]
path = ".proteus/events.jsonl"
'''


def prepare_case(args, fixtures, case, rows):
    if args.link_fixtures and args.mode != "resume-idle":
        raise ValueError("canonical hardlinks are forbidden for active AgentControl runs")
    case.mkdir(parents=True, exist_ok=False)
    entries = {}
    for source in fixtures["sessions"]:
        if source["messages"] != rows:
            continue
        root = case / "peers" / f"peer-{source['peer']}" / "config"
        configs = root / "configs"
        configs.mkdir(parents=True)
        session = root / source["relative_session"]
        def clone_file(source_file, target_file):
            relative = str(Path(source_file).relative_to(source["session_dir"]))
            if relative in source["canonical_files"]:
                if digest(source_file) != source["canonical_files"][relative]:
                    raise ValueError("source canonical fixture changed before cloning")
                if args.link_fixtures:
                    os.link(source_file, target_file)
                    return target_file
            elif args.mode == "resume-idle" and re.fullmatch(r"\.storage-cache-[0-9a-f]{64}\.json", relative):
                # Published worker read-cache files belong to the old session locator.
                # Only skip root-level derived files in the fresh copy, not canonical blobs.
                return
            # CoW when supported; byte-copy fallback preserves canonical source.
            subprocess.run(["cp", "--reflink=auto", "--sparse=always", "--preserve=mode,timestamps",
                            "--", source_file, target_file], check=True, capture_output=True)
            return target_file
        shutil.copytree(source["session_dir"], session, copy_function=clone_file)
        config = configs / "peer.toml"
        config.write_text(profile(args.module, args.delay_ms, args.storage))
        seed = json.loads(Path(source["seed_summary"]).read_text())
        entries[str(config)] = dict(peer=source["peer"], session_dir=str(session),
                                   source_seed=str(source["seed_summary"]),
                                   canonical_files=source["canonical_files"],
                                   **display_entry(seed, rows),
                                   model_history_rows=seed.get("model_history_rows", rows))
        if getattr(args, "restart_head", None):
            # The typed fixture has only history mutations plus optional request/response pairs.
            mutations = seed["history_mutations"]
            entries[str(config)]["seed_revision"] = dict(history_revision=mutations,
                    session_seq=mutations + 2 * seed["stored_model_requests"])
        del seed  # Release the full ID lists before loading the next peer.
    if len(entries) != args.peers or len({entry["session_id"] for entry in entries.values()}) != args.peers:
        raise ValueError("expected exactly one distinct seeded session per peer")
    parent = case / "parent-config" / "configs" / "parent.toml"
    parent.parent.mkdir(parents=True)
    parent.write_text(profile(args.module, args.delay_ms, args.storage))
    manifest = dict(version=1, binary=str(args.binary), workspace=fixtures["workspace"],
                    entries=entries, launch_log=str(case / "launcher.jsonl"),
                    parent_config=str(parent), rounds=args.rounds,
                    model_history_rows=fixtures["spec"].get("model_history_rows"),
                    canonical_copy_mode="read-only-hardlinks" if args.link_fixtures else "reflink-or-copy")
    write_json(case / "manifest.json", manifest)
    return manifest
