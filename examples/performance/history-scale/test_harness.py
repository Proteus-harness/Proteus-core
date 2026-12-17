"""Bounded unit/exec checks, without Core builds, GUI or user sessions."""
import copy
import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
from types import SimpleNamespace
import unittest

from journal import digest, message_digest, read_blob, seed_summary, verify_active
from launcher import MANIFEST_ENV, plan
from clone_read import snapshot_summary
from resume_idle import check_snapshot
from fixtures import prepare_case, prepare_fixtures
from measurement import Metrics
from ui_probe import check_display_rows
from verify import verify_case

HERE = Path(__file__).resolve().parent


class FailureLogTests(unittest.TestCase):
    def test_stderr_tail_matches_text_slice_across_chunk_and_newline_boundaries(self):
        from active import stderr_tail
        with tempfile.TemporaryDirectory() as root:
            path = Path(root) / "stderr.log"
            for content in ("", "brief", "а" * 32767 + "\r\n" + "💡\rβ" * 701):
                path.write_text(content)
                for limit in (3000, 6000):
                    self.assertEqual(stderr_tail(path, limit), path.read_text()[-limit:])


class LauncherTests(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory()
        self.root = Path(self.temporary.name).resolve()
        self.workspace = self.root / "workspace"
        self.workspace.mkdir()
        self.config = self.root / "config/configs/peer.toml"
        self.config.parent.mkdir(parents=True)
        self.config.write_text("# synthetic\n")
        self.session = self.root / "config/sessions/workspace/0000000001"
        self.session.mkdir(parents=True)
        (self.session / "journal.jsonl").write_text("{}\n")
        self.binary = self.root / "fake-core"
        self.binary.write_text(f"#!{sys.executable}\nimport os,sys,json\nprint(json.dumps(dict(pid=os.getpid(),argv=sys.argv)))\n")
        self.binary.chmod(0o755)
        self.manifest = dict(version=1, binary=str(self.binary), workspace=str(self.workspace),
                             entries={str(self.config): dict(session_dir=str(self.session))},
                             launch_log=str(self.root / "launch.jsonl"))
        self.argv = ["--config", str(self.config), "--cwd", str(self.workspace), "--new-session", "server", "stdio"]

    def tearDown(self):
        self.temporary.cleanup()

    def test_exact_exec_reuses_pid_and_preserves_stdout(self):
        path = self.root / "manifest.json"
        path.write_text(json.dumps(self.manifest))
        process = subprocess.run([sys.executable, str(HERE / "launcher.py"), *self.argv],
                                 env=dict(os.environ, **{MANIFEST_ENV: str(path)}),
                                 capture_output=True, text=True, check=True, timeout=5)
        output = json.loads(process.stdout)
        launch = json.loads((self.root / "launch.jsonl").read_text())
        self.assertEqual(output["pid"], launch["pid"])
        self.assertEqual(output["argv"], launch["argv"])
        self.assertNotIn("--new-session", output["argv"])
        self.assertEqual(output["argv"].count("--resume-session"), 1)
        self.assertEqual(output["argv"][-2:], ["server", "stdio"])

    def test_rejects_duplicate_flags_extra_arguments_and_unknown_configs(self):
        for argv in (self.argv + ["--new-session"], self.argv + ["extra"],
                     self.argv[:4] + ["--resume-session", str(self.session), "server", "stdio"],
                     ["--config", str(self.root / "not-allowlisted.toml"), *self.argv[2:]]):
            with self.subTest(argv=argv), self.assertRaises((ValueError, FileNotFoundError)):
                plan(argv, self.manifest)
        manifest = copy.deepcopy(self.manifest)
        manifest["workspace"] = str(self.root)
        with self.assertRaises(ValueError):
            plan(self.argv, manifest)
        manifest = copy.deepcopy(self.manifest)
        manifest["entries"][str(self.config)]["session_dir"] = str(self.workspace)
        with self.assertRaises(ValueError):
            plan(self.argv, manifest)


def message(index):
    return dict(id=f"message-{index}", role="User" if index % 2 == 0 else "Assistant",
                parts=[dict(part_id=f"part-{index}", provenance="user", scope="conversation",
                            payload={"Text": dict(text=f"Fixture row {index}\nСинтетический текст для замера памяти и прокрутки. ")})],
                metadata=None)


def inline(kind, payload, seq, turn=None):
    return dict(schema_version=21, session_seq=seq, session_id="synthetic-session", turn_id=turn,
                kind=kind, payload=dict(storage="inline", value=payload))


class PreservationTests(unittest.TestCase):
    def test_shared_blob_checks_chunk_and_expanded_hashes(self):
        with tempfile.TemporaryDirectory() as folder:
            session = Path(folder)
            shared = session / "blobs/shared"
            shared.mkdir(parents=True)
            chunks = [b'{"x":', b'123}']
            payload = b"".join(chunks)
            sha = hashlib.sha256(payload).hexdigest()
            leaf = Path("blobs") / f"{sha}.json"
            ref = dict(sha256=sha, bytes=len(payload), relative_path=str(leaf))
            parts = []
            for chunk in chunks:
                key = hashlib.sha256(chunk).hexdigest()
                part = shared / f"{key}.bin"
                part.write_bytes(chunk)
                parts.append(dict(sha256=key, bytes=len(chunk)))
            manifest = dict(bytes=len(payload), sha256=sha, chunks=parts)
            def write_manifest():
                (session / leaf).write_bytes(b"PROTEUS-SHARED-BLOB-1\n" + json.dumps(manifest).encode())
            write_manifest()
            self.assertEqual(read_blob(session, ref), {"x": 123})
            parts.reverse()
            write_manifest()
            with self.assertRaisesRegex(ValueError, "canonical blob size/hash mismatch"):
                read_blob(session, ref)
            part.write_bytes(b"321}")
            with self.assertRaisesRegex(ValueError, "chunk hash mismatch"):
                read_blob(session, ref)

    def test_split_appends_match_single_append_and_reject_another_session(self):
        with tempfile.TemporaryDirectory() as folder:
            session = Path(folder)
            journal = session / "journal.jsonl"
            def append(seq, rows):
                return inline("history_mutated", dict(mutation="append", messages=rows,
                              previous_revision=seq-1, new_revision=seq), seq)
            rows = [message(i) for i in range(7)]
            journal.write_text(json.dumps(append(1, rows)) + "\n")
            expected = seed_summary(session, 7, 1)
            parts = [append(1, rows[:3]), append(2, rows[3:])]
            journal.write_text("".join(json.dumps(p) + "\n" for p in parts))
            actual = seed_summary(session, 7, 1)
            self.assertEqual(actual, dict(expected, history_mutations=2))
            parts[1]["session_id"] = "another"
            journal.write_text("".join(json.dumps(p) + "\n" for p in parts))
            with self.assertRaisesRegex(ValueError, "incomplete initial"):
                seed_summary(session, 7, 1)

    def test_fixture_spec_keeps_uncompacted_input_separate(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            workspace = root / "workspace"
            workspace.mkdir()
            payload = workspace / "payload.txt"
            payload.write_text("synthetic")
            stored = dict(spec=dict(version=1, messages=[8], peers=1, text_repeats=1, payload_kib=1),
                          workspace=str(workspace), payload_sha256=digest(payload), sessions=[])
            (root / "fixtures.json").write_text(json.dumps(stored))
            args = SimpleNamespace(fixtures=root, messages=[8], peers=1, text_repeats=1, payload_kib=1,
                                   model_history_rows=None, seed_model_requests=0, request_payload_kib=0)
            self.assertEqual(prepare_fixtures(args), stored)
            args.model_history_rows = 3
            with self.assertRaisesRegex(ValueError, "specification differs"):
                prepare_fixtures(args)
            args.model_history_rows = None
            args.seed_model_requests = 1
            with self.assertRaisesRegex(ValueError, "specification differs"):
                prepare_fixtures(args)

    def test_read_only_case_and_reused_fixture_reject_new_canonical_files(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            session = root / "session"
            (session / "blobs/shared").mkdir(parents=True)
            journal = session / "journal.jsonl"
            journal.write_bytes(b"original journal")
            known = session / "blobs/original.json"
            known.write_bytes(b"original blob")
            workspace = root / "workspace"
            workspace.mkdir()
            payload = workspace / "payload.txt"
            payload.write_bytes(b"synthetic")
            canonical = {"journal.jsonl": digest(journal), "blobs/original.json": digest(known)}
            entry = dict(session_dir=str(session), canonical_files=canonical, peer=0, rows=8)
            spec = dict(version=1, messages=[8], peers=1, text_repeats=1, payload_kib=1,
                        model_history_rows=None, seed_model_requests=0, request_payload_kib=0)
            fixture = dict(spec=spec, workspace=str(workspace), payload_sha256=digest(payload),
                           sessions=[entry])
            (root / "fixtures.json").write_text(json.dumps(fixture))
            args = SimpleNamespace(fixtures=root, **spec)
            manifest = root / "manifest.json"
            manifest.write_text(json.dumps(dict(entries={"profile.toml": entry})))

            (session / "derived-cache").write_bytes(b"permitted derived data")
            self.assertEqual(prepare_fixtures(args), fixture)
            self.assertEqual(verify_case(manifest, "resume-idle"),
                             [dict(peer=0, rows=8, canonical_unchanged=True)])

            added = session / "blobs/shared/extra.bin"
            added.write_bytes(b"unplanned canonical bytes")
            for check in (lambda: prepare_fixtures(args), lambda: verify_case(manifest, "resume-idle")):
                with self.subTest(check=check), self.assertRaisesRegex(ValueError, r"added=.*extra\.bin"):
                    check()

    def test_auxiliary_payload_seed_verifies_bytes_and_paired_exchanges(self):
        with tempfile.TemporaryDirectory() as temporary:
            session = Path(temporary)
            messages = [message(index) for index in range(4)]
            initial = inline("history_mutated", dict(mutation="append", messages=messages, compaction=None), 1)
            extra = message(99)
            extra["role"] = "System"
            extra["parts"][0]["payload"]["Text"]["text"] = "SYNTHETIC_REQUEST_PAYLOAD_".ljust(1024, "x")
            request = inline("model_request_recorded", dict(exchange_id="exchange", origin="auxiliary",
                             owner={"owner": "workflow"}, request=dict(messages=messages + [extra])), 2)
            response = inline("model_response_recorded", dict(exchange_id="exchange", outcome=dict(status="response")), 3)
            journal = session / "journal.jsonl"
            def write(rows):
                journal.write_text("".join(json.dumps(row) + "\n" for row in rows))
            write([initial, request, response])
            summary = seed_summary(session, 4, 1, seed_model_requests=1, request_payload_kib=1)
            self.assertEqual(summary["stored_request_extra_payload_bytes"], 1024)
            self.assertEqual(summary["rows"], 4)
            with self.assertRaisesRegex(ValueError, "only typed-seeder"):
                seed_summary(session, 4, 1)
            write([initial, request])
            with self.assertRaisesRegex(ValueError, "exchanges are missing"):
                seed_summary(session, 4, 1, seed_model_requests=1, request_payload_kib=1)
            changed = copy.deepcopy(request)
            changed["payload"]["value"]["request"]["messages"][-1]["parts"][0]["payload"]["Text"]["text"] = "x" * 1024
            write([initial, changed, response])
            with self.assertRaisesRegex(ValueError, "payload differs"):
                seed_summary(session, 4, 1, seed_model_requests=1, request_payload_kib=1)

    def test_compacted_seed_keeps_full_display_and_exact_active_tail(self):
        with tempfile.TemporaryDirectory() as temporary:
            session = Path(temporary)
            messages = [message(index) for index in range(8)]
            report = dict(changed=True, input_messages=8, output_messages=3,
                          summary_source="history-scale-fixture-tail", summary=None)
            initial = inline("history_mutated", dict(mutation="append", messages=messages, compaction=None), 1)
            compact = inline("history_mutated", dict(mutation="replace", messages=messages[-3:], compaction=report), 2)
            journal = session / "journal.jsonl"
            def write(rows):
                journal.write_text("".join(json.dumps(row) + "\n" for row in rows))
            write([initial, compact])
            seed = seed_summary(session, 8, 1, model_history_rows=3)
            self.assertEqual((seed["display_rows"], seed["model_history_rows"]), (8, 3))
            self.assertEqual(len(seed["ids"]), 8)
            self.assertEqual(seed["model_ids"], [message["id"] for message in messages[-3:]])
            self.assertEqual(seed["messages_sha256"], message_digest(messages)[1])
            self.assertEqual(seed["model_messages_sha256"], message_digest(messages[-3:])[1])
            changed = copy.deepcopy(compact)
            changed["payload"]["value"]["messages"][0]["metadata"] = {"changed": True}
            write([initial, changed])
            with self.assertRaisesRegex(ValueError, "declared synthetic tail"):
                seed_summary(session, 8, 1, model_history_rows=3)
            write([initial, compact])
            with self.assertRaisesRegex(ValueError, "declared synthetic tail"):
                seed_summary(session, 8, 1)
            write([initial])
            with self.assertRaisesRegex(ValueError, "compaction is missing"):
                seed_summary(session, 8, 1, model_history_rows=3)
            extra = dict(id="current-user", role="User", parts=[], metadata=None)
            request = dict(request=dict(messages=copy.deepcopy(messages[-3:]) + [extra]))
            rows = [initial, compact,
                    inline("model_request_recorded", request, 3, "turn-1"),
                    inline("model_request_recorded", request, 4, "turn-1"),
                    inline("history_mutated", dict(mutation="checkpoint", messages=messages[-3:] + [extra], compaction=None), 5, "turn-1"),
                    inline("turn_settled", dict(status="success"), 6, "turn-1")]
            write(rows)
            verified = verify_active(session, seed, 1)
            self.assertEqual((verified["display_rows"], verified["model_history_rows"]), (8, 3))
            self.assertEqual(verified["first_requests"]["turn-1"]["seeded_messages"], 3)
            self.assertEqual(verified["model_requests"], 2)
            # Same global counts, but the requests belong to a different turn.
            changed = copy.deepcopy(rows)
            changed[-1]["turn_id"] = "unrelated-turn"
            write(changed)
            with self.assertRaisesRegex(ValueError, "turn/model request count mismatch"):
                verify_active(session, seed, 1)
            changed = copy.deepcopy(rows)
            changed[2]["payload"]["value"]["request"]["messages"].insert(0, message(0))
            write(changed)
            with self.assertRaisesRegex(ValueError, "model request lost"):
                verify_active(session, seed, 1)
            changed = copy.deepcopy(rows)
            changed[4]["payload"]["value"]["mutation"] = "replace"
            write(changed)
            with self.assertRaisesRegex(ValueError, "reset persistent UI"):
                verify_active(session, seed, 1)

    def test_readonly_hardlinks_and_active_rejection(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            source = root / "source/sessions/workspace/seed"
            source.mkdir(parents=True)
            journal = source / "journal.jsonl"
            journal.write_text("synthetic canonical input\n")
            summary = root / "seed.json"
            summary.write_text(json.dumps(dict(session_id="seed", tail=[])))
            fixtures = dict(workspace=str(root), spec=dict(model_history_rows=None), sessions=[dict(messages=1, peer=0, session_dir=str(source),
                            relative_session="sessions/workspace/seed", seed_summary=str(summary),
                            canonical_files={"journal.jsonl": digest(journal)})])
            args = SimpleNamespace(link_fixtures=True, mode="resume-idle", module=Path(sys.executable),
                                   storage=root / "synthetic-storage",
                                   binary=Path(sys.executable), delay_ms=500, rounds=1, peers=1)
            manifest = prepare_case(args, fixtures, root / "case", 1)
            copied = Path(next(iter(manifest["entries"].values()))["session_dir"]) / "journal.jsonl"
            self.assertEqual(journal.stat().st_ino, copied.stat().st_ino)
            # Even if a reusable seed was opened elsewhere, its derived read
            # pages must not silently become the first launch's cache.
            cache = ".storage-cache-" + "1" * 64 + ".json"
            (source / cache).write_text("derived page")
            (source / "blobs").mkdir()
            durable = source / "blobs" / cache
            durable.write_text("canonical content with a similar basename")
            fixtures["sessions"][0]["canonical_files"]["blobs/"+cache] = digest(durable)
            (source / ".storage-catalog-v1.json").write_text("storage state")
            for links in (False, True):
                args.link_fixtures = links
                manifest = prepare_case(args, fixtures, root / f"empty-cache-{links}", 1)
                target = Path(next(iter(manifest["entries"].values()))["session_dir"])
                self.assertFalse((target / cache).exists(), "derived page copied into first launch")
                self.assertEqual((source / cache).read_text(), "derived page")
                self.assertEqual((target / ".storage-catalog-v1.json").read_text(), "storage state")
                self.assertEqual((target / "blobs" / cache).read_bytes(), durable.read_bytes())
                self.assertEqual((target / "journal.jsonl").read_bytes(), journal.read_bytes())
                self.assertEqual((target / "journal.jsonl").samefile(journal), links)
            args.mode = "agent-control"
            with self.assertRaisesRegex(ValueError, "forbidden"):
                prepare_case(args, fixtures, root / "active-case", 1)

    def test_idle_cpu_uses_weighted_interval_mean(self):
        metrics = Metrics.__new__(Metrics)
        metrics.tree = SimpleNamespace(last={}, clock_ticks=100, totals=lambda: {})
        metrics.samples_by_phase = {"idle": []}
        for elapsed, ticks in ((0.1, 10), (0.9, 0)):
            metrics.samples_by_phase["idle"].append(dict(interval_seconds=elapsed, phase_interval_eligible=True, rss_kib=10, pss_kib=8,
                pss_swap_kib=9, swap_pss_kib=1, private_kib=4, cpu_percent_one_core=100 * ticks / 100 / elapsed,
                interval_counters=dict(cpu_ticks=ticks, read_bytes=0, write_bytes=0, rchar=0, wchar=0)))
        phase = metrics.summary()["phases"]["idle"]
        self.assertAlmostEqual(phase["cpu_percent_one_core_weighted_mean"], 10)
        self.assertEqual(phase["swap_pss_kib"]["median"], 1)

    def test_snapshot_full_baseline_and_paged_current_agree(self):
        messages = [dict(message_id=f"message-{index}", text=f"row {index}") for index in range(100)]
        entry = dict(session_id="seed", rows=100, tail=messages[-50:])
        baseline = dict(session_id="seed", transcript=messages)
        current = dict(session_id="seed", transcript=messages[-50:], history=dict(before=50))
        self.assertEqual(check_snapshot(baseline, entry)["total_messages"], 100)
        self.assertEqual(check_snapshot(current, entry)["total_messages"], 100)
        current["transcript"][-1] = dict(message_id="changed", text="row 99")
        with self.assertRaises(ValueError):
            check_snapshot(current, entry)

    def test_snapshot_readers_refuse_malformed_offsets_before_counting_rows(self):
        messages = [dict(message_id=f"message-{i}", text=f"row {i}") for i in range(51)]
        entry = dict(session_id="seed", rows=50, tail=messages[-50:])
        full = dict(session_id="seed", transcript=messages[-50:])
        readers = (
            lambda snapshot: check_snapshot(snapshot, entry)["total_messages"],
            lambda snapshot: check_display_rows(snapshot, entry, exact=False),
            lambda snapshot: snapshot_summary(snapshot, "seed")["total_messages"],
        )
        for read in readers:
            for snapshot in (full, dict(full, history=None), dict(full, history={})):
                self.assertEqual(read(snapshot), 50)
            self.assertEqual(read(dict(full, history=dict(before=0))), 50)
            for value in (
                dict(full, transcript=messages, history=dict(before=-1)),
                dict(full, history=dict(before=False)),
                dict(full, history=dict(before=0.0)),
                dict(full, history=dict(before=None)),
                dict(full, history=False),
                dict(full, history=[]),
                dict(full, transcript="not a transcript"),
            ):
                with self.subTest(reader=read, snapshot=value), self.assertRaisesRegex(ValueError, "invalid HTTP snapshot"):
                    read(value)

    def test_compacted_snapshot_checks_the_notice_and_the_preceding_page_tail(self):
        messages = [dict(message_id=f"message-{i}", text=f"row {i}") for i in range(100)]
        entry = dict(session_id="seed", rows=100, seed_compacted=True, tail=messages[-50:])
        notice = dict(role="system", text="Контекст автоматически сжат", message_id=None)
        for count in (49, 100):
            page = [*messages[-count:], notice]
            snapshot = dict(session_id="seed", transcript=page, history=dict(before=100-count))
            self.assertEqual(check_snapshot(snapshot, entry)["total_messages"], 101)
            for wrong in (dict(notice, role="user"), dict(notice, message_id="fake"), dict(notice, text="")):
                page[-1] = wrong
                with self.assertRaises(ValueError):
                    check_snapshot(snapshot, entry)
            page[-1] = notice
            page[-2] = dict(page[-2], message_id="wrong")
            with self.assertRaises(ValueError):
                check_snapshot(snapshot, entry)
        with self.assertRaises(ValueError):
            check_snapshot(dict(session_id="seed", transcript=messages), entry)

    def test_active_preflight_counts_only_the_declared_final_notice(self):
        messages = [dict(message_id=str(i), text=str(i)) for i in range(51)]
        notice = dict(role="system", text="Контекст автоматически сжат", message_id=None)
        seed = dict(session_id="seed", rows=51, model_history_rows=51, tail=messages[-50:])
        snapshot = dict(session_id="seed", transcript=messages)
        self.assertEqual(check_display_rows(snapshot, seed, exact=True), 51)
        snapshot.update(transcript=messages[-49:] + [notice], history=dict(before=2))
        with self.assertRaises(ValueError):
            check_display_rows(snapshot, seed, exact=True)
        seed["seed_compaction"] = dict(changed=True)
        self.assertEqual(check_display_rows(snapshot, seed, exact=True), 52)
        for transcript in (messages[-49:], messages[-50:], messages[-48:] + [notice, notice],
                           [notice] + messages[-49:], messages[-49:] + [dict(notice, role="user")],
                           messages[-49:] + [dict(role="system", text=notice["text"])]):
            with self.assertRaises(ValueError):
                check_display_rows(dict(snapshot, transcript=transcript), seed, exact=True)
        snapshot["transcript"].append(dict(message_id="new", text="new turn"))
        self.assertEqual(check_display_rows(snapshot, seed, exact=False), 53)
        with self.assertRaises(ValueError):
            check_display_rows(snapshot, seed, exact=True)

    def test_seed_preservation_active_requests_and_negative_controls(self):
        with tempfile.TemporaryDirectory() as temporary:
            session = Path(temporary)
            messages = [message(index) for index in range(4)]
            initial = inline("history_mutated", dict(mutation="append", messages=messages, compaction=None), 1)
            journal = session / "journal.jsonl"
            journal.write_text(json.dumps(initial) + "\n")
            seed = seed_summary(session, 4, 1)
            self.assertEqual(seed["messages_sha256"], message_digest(messages)[1])
            extra = dict(id="current-user", role="User", parts=[], metadata=None)
            request = dict(request=dict(messages=copy.deepcopy(messages) + [extra]))
            records = [initial,
                       inline("model_request_recorded", request, 2, "turn-1"),
                       inline("model_request_recorded", request, 3, "turn-1"),
                       inline("history_mutated", dict(mutation="checkpoint", messages=messages + [extra], compaction=None), 4, "turn-1"),
                       inline("turn_settled", dict(status="success"), 5, "turn-1")]
            def write(rows):
                journal.write_text("".join(json.dumps(row) + "\n" for row in rows))
            write(records)
            self.assertEqual(verify_active(session, seed, 1)["seeded_messages"], 4)
            changed = copy.deepcopy(records)
            changed[1]["payload"]["value"]["request"]["messages"][0]["id"] = "lost"
            write(changed)
            with self.assertRaisesRegex(ValueError, "model request lost"):
                verify_active(session, seed, 1)
            changed = copy.deepcopy(records)
            changed[3]["payload"]["value"]["messages"] = [extra]
            write(changed)
            with self.assertRaisesRegex(ValueError, "discarded"):
                verify_active(session, seed, 1)
            changed = copy.deepcopy(records)
            changed[3]["payload"]["value"]["compaction"] = dict(changed=True)
            write(changed)
            with self.assertRaisesRegex(ValueError, "compacted"):
                verify_active(session, seed, 1)

    def test_blob_hash_negative_control(self):
        with tempfile.TemporaryDirectory() as temporary:
            session = Path(temporary)
            payload = dict(mutation="append", messages=[message(0)], compaction=None)
            (session / "blobs").mkdir()
            blob = session / "blobs/temp.json"
            blob.write_text(json.dumps(payload))
            sha = digest(blob)
            blob = blob.rename(session / "blobs" / f"{sha}.json")
            record = inline("history_mutated", payload, 1)
            record["payload"] = dict(storage="blob", sha256=sha, bytes=blob.stat().st_size,
                                     relative_path=f"blobs/{sha}.json")
            (session / "journal.jsonl").write_text(json.dumps(record) + "\n")
            self.assertEqual(seed_summary(session, 1, 1)["rows"], 1)
            blob.write_text("corrupted")
            with self.assertRaisesRegex(ValueError, "size/hash mismatch"):
                seed_summary(session, 1, 1)


if __name__ == "__main__":
    unittest.main()
