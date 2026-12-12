#!/usr/bin/env python3
"""Separate post-measurement process: canonical preservation and cold HTTP recovery."""
import argparse
import json
import shutil
import tempfile
from pathlib import Path

from journal import digest, require_canonical_file_set, seed_summary, verify_active


def _read_active_seed(path):
    seed = json.loads(Path(path).read_text())
    if isinstance(seed, dict):
        # The active history normally repeats a suffix of the display history.
        # Share equal strings only, preserving both lists and any mismatches.
        ui, model = seed.get("ids"), seed.get("model_ids")
        if isinstance(ui, list) and isinstance(model, list) and len(model) <= len(ui):
            for i, key in enumerate(reversed(model), 1):
                if isinstance(key, str) and key == ui[-i]:
                    model[-i] = ui[-i]
    return seed


def verify_case(path, mode, preflight=False):
    case = path.parent
    manifest = json.loads(path.read_text())
    results = []
    for config, entry in manifest["entries"].items():
        session = Path(entry["session_dir"])
        if preflight or mode == "resume-idle":
            require_canonical_file_set(session, entry["canonical_files"])
        for relative, original in entry["canonical_files"].items():
            file = session / relative
            if relative == "journal.jsonl" and mode == "agent-control" and not preflight:
                # Execution appends facts. Its exact original prefix must survive.
                source = Path(entry["source_seed"]).parent / "config"
                # The original bytes are located via the canonical fixture path.
                seed_journals = list(source.rglob("journal.jsonl"))
                if len(seed_journals) != 1:
                    raise ValueError("expected exactly one original seed journal")
                with seed_journals[0].open("rb") as seed_stream, file.open("rb") as stream:
                    while chunk := seed_stream.read(64 * 1024):
                        if stream.read(len(chunk)) != chunk:
                            raise ValueError("original canonical journal prefix changed")
            elif digest(file) != original:
                raise ValueError(f"canonical seed file changed: {file}")
        if mode == "resume-idle" and not preflight:
            results.append(dict(peer=entry["peer"], rows=entry["rows"], canonical_unchanged=True))
            continue
        if preflight:
            seed = json.loads(Path(entry["source_seed"]).read_text())
            verified = dict(preflight=True, canonical_unchanged=True)
            stage = "preflight"
        else:
            seed = _read_active_seed(entry["source_seed"])
            verified = verify_active(session, seed, manifest["rounds"])
            stage = "post-active"

        # The cold runtime only checks display anchors. Drop both per-row
        # indexes after the independent journal check, before starting Core.
        if isinstance(seed, dict):
            seed.pop("ids", None)
            seed.pop("model_ids", None)
        from ui_probe import probe
        cold_ui = probe(manifest["binary"], config, manifest["workspace"], session, seed,
                        case / f"{stage}-ui-peer-{entry['peer']}.json", exact=preflight)
        result = dict(peer=entry["peer"], **verified, cold_ui=cold_ui)
        if not preflight:
            result["journal_sha256"] = cold_ui["journal_sha256"]
        results.append(result)
        del seed
    return results


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    seed = commands.add_parser("seed")
    seed.add_argument("session", type=Path)
    seed.add_argument("rows", type=int)
    seed.add_argument("text_repeats", type=int)
    seed.add_argument("output", type=Path)
    seed.add_argument("--model-history-rows", type=int)
    seed.add_argument("--seed-model-requests", type=int, default=0)
    seed.add_argument("--request-payload-kib", type=int, default=0)
    case = commands.add_parser("case")
    case.add_argument("manifest", type=Path)
    case.add_argument("mode", choices=("resume-idle", "agent-control"))
    case.add_argument("output", type=Path)
    preflight = commands.add_parser("preflight")
    preflight.add_argument("manifest", type=Path)
    preflight.add_argument("output", type=Path)
    args = parser.parse_args()
    if args.command == "seed":
        result = seed_summary(args.session, args.rows, args.text_repeats, args.model_history_rows,
                              args.seed_model_requests, args.request_payload_kib)
        # Stream both ID lists without building a full JSON string.
        # Do not truncate an existing result until serialization has succeeded.
        with tempfile.TemporaryFile(mode="w+") as staged:
            json.dump(result, staged, ensure_ascii=False, indent=2)
            staged.write("\n")
            staged.seek(0)
            with args.output.open("wb") as output:
                shutil.copyfileobj(staged.buffer, output)
    else:
        result = verify_case(args.manifest, args.mode if args.command == "case" else "agent-control",
                             preflight=args.command == "preflight")
        args.output.write_text(json.dumps(result, ensure_ascii=False, indent=2) + "\n")


if __name__ == "__main__":
    main()
