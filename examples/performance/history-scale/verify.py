#!/usr/bin/env python3
"""Separate post-measurement process: canonical preservation and cold HTTP recovery."""
import argparse
import json
from pathlib import Path

from journal import digest, require_canonical_file_set, seed_summary, verify_active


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
        if preflight:
            from ui_probe import probe
            seed = json.loads(Path(entry["source_seed"]).read_text())
            cold_ui = probe(manifest["binary"], config, manifest["workspace"], session, seed,
                            case / f"preflight-ui-peer-{entry['peer']}.json", exact=True)
            results.append(dict(peer=entry["peer"], preflight=True, canonical_unchanged=True, cold_ui=cold_ui))
            continue
        if mode == "resume-idle":
            results.append(dict(peer=entry["peer"], rows=entry["rows"], canonical_unchanged=True))
            continue
        seed = json.loads(Path(entry["source_seed"]).read_text())
        verified = verify_active(session, seed, manifest["rounds"])
        from ui_probe import probe
        cold_ui = probe(manifest["binary"], config, manifest["workspace"], session, seed,
                        case / f"post-active-ui-peer-{entry['peer']}.json")
        results.append(dict(peer=entry["peer"], **verified, cold_ui=cold_ui,
                            journal_sha256=cold_ui["journal_sha256"]))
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
    else:
        result = verify_case(args.manifest, args.mode if args.command == "case" else "agent-control",
                             preflight=args.command == "preflight")
    args.output.write_text(json.dumps(result, ensure_ascii=False, indent=2) + "\n")


if __name__ == "__main__":
    main()
