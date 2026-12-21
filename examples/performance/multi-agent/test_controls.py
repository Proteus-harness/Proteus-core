"""Synthetic identity and evidence guards; never signal an existing process."""
from contextlib import closing
import importlib.util
from pathlib import Path
import sqlite3
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch
from uuid import UUID

HERE = Path(__file__).resolve().parent
spec = importlib.util.spec_from_file_location("legacy_proc", HERE / "proc.py")
proc = importlib.util.module_from_spec(spec)
spec.loader.exec_module(proc)

sys.path.insert(0, str(HERE))
from run import verified_journals


def write_turn(journal, key, *answers):
    """Seed only the journal read by verified_journals, not a resumable worker database."""
    session, thread, turn = key
    opened = dict(task=dict(text="read payload.txt", cwd="/synthetic"), intent=None,
                  base_history_revision=0, module_epoch=0, config_snapshot={})
    entries = [dict(kind="turn_opened", payload=opened)]
    for text in answers:
        entries.append(dict(kind="turn_settled", payload=dict(
            status="success", output=dict(text=text, metadata=None), error=None)))

    records = []
    with closing(sqlite3.connect(journal)) as db, db:
        db.execute("""CREATE TABLE IF NOT EXISTS journal (
                sequence INTEGER PRIMARY KEY CHECK(sequence>0), record_id TEXT UNIQUE NOT NULL, payload BLOB NOT NULL
            )""")
        db.execute("DELETE FROM journal")
        for seq, entry in enumerate(entries, 1):
            rid = UUID(int=10 + seq)
            row = dict(schema_version=21, record_id=str(rid), session_seq=seq, timestamp_ms=seq,
                       session_id=session, execution_id=str(UUID(int=5)) if seq == 1 else None,
                       thread_id=thread, turn_id=turn, entry=entry)
            records.append(row)
            db.execute("INSERT INTO journal VALUES (?, ?, ?)", (seq, str(rid), b"opaque physical record " + rid.bytes))
    return records


class FixtureStorage:
    def __init__(self, journal):
        self.journal = journal
        self.records = []
        self.open = False

    def execute(self, method, **fields):
        if method == "list_candidates":
            return {"sessions": [{"record_location": str(self.journal), "session": {"key": "fixture"}}]}
        if method == "open_snapshot":
            assert not self.open
            self.open = True
            return {"snapshot": {"revision": {"session_seq": len(self.records)}}}
        if method == "read_records":
            assert self.open
            # Return one row per page, including when the caller requests more.
            start = fields["after_seq"]
            end = start + 1
            return {"page": {"snapshot": fields["snapshot"], "records": self.records[start:end],
                             "next_after_seq": end if end < len(self.records) else None}}
        assert method == "release_snapshot" and self.open
        self.open = False
        return {}


class ControlsTests(unittest.TestCase):
    def test_canonical_journal_and_runtime_results_must_agree(self):
        with tempfile.TemporaryDirectory(dir=HERE) as temporary:
            work = Path(temporary)
            journal = (work / "config/sessions/peer/.conversation" / str(UUID(int=1))
                       / str(UUID(int=2)) / "conversation.sqlite")
            journal.parent.mkdir(parents=True)
            key = tuple(str(UUID(int=i)) for i in (3, 6, 7))
            expected = "SYNTHETIC_PAYLOAD_abc"
            answer = f"Fake final answer after tool result:\n{expected}"
            storage = FixtureStorage(journal)
            storage.records = write_turn(journal, key, answer)
            source = journal.read_bytes()
            events = [
                ("ModelRequestPrepared", {}),
                ("ToolCallRequested", {"call": {"id": "call", "name": "read_file", "args": {"path": "payload.txt"}}}),
                ("ToolFinished", {"result": {"call_id": "call", "ok": True, "output": expected}}),
                ("ModelResponseReceived", {}),
                ("ModelRequestPrepared", {}),
                ("ModelResponseReceived", {}),
                ("TurnFinished", {"output": {"text": answer}}),
            ]
            observations = {key: events}
            self.assertEqual(verified_journals(work, observations, 1, 1, expected, storage)[0]["recorded_round_trips"], 1)
            self.assertEqual(journal.read_bytes(), source)
            with self.assertRaisesRegex(AssertionError, "unexpected model/tool/turn sequence"):
                verified_journals(work, {("other", *key[1:]): events}, 1, 1, expected, storage)
            events[2][1]["result"]["output"] = "incorrect"
            with self.assertRaisesRegex(AssertionError, "incorrect tool payload"):
                verified_journals(work, observations, 1, 1, expected, storage)
            events[2][1]["result"]["output"] = expected
            events[-1][1]["output"]["text"] = "incorrect"
            with self.assertRaisesRegex(AssertionError, "incorrect final answer"):
                verified_journals(work, observations, 1, 1, expected, storage)
            events[-1][1]["output"]["text"] = answer
            storage.records = write_turn(journal, key, "incorrect")
            with self.assertRaisesRegex(AssertionError, "incorrect persisted answer"):
                verified_journals(work, observations, 1, 1, expected, storage)
            storage.records = write_turn(journal, key, answer, answer)
            with self.assertRaisesRegex(AssertionError, "settlement without one open turn"):
                verified_journals(work, observations, 1, 1, expected, storage)

    def test_reused_root_and_its_children_are_never_adopted(self):
        original = {100: {"start_ticks":10,"parent":1}}
        replaced = {100: {"start_ticks":99,"parent":1}, 101:{"start_ticks":100,"parent":100}}
        with patch.object(proc, "table", side_effect=[original,replaced]):
            tree = proc.Tree(100)
            self.assertEqual(tree.sample()["processes"], [])
        self.assertEqual(tree.owned, {})

    def test_refused_run_preserves_existing_binary_manifest(self):
        with tempfile.TemporaryDirectory(dir=HERE) as temporary:
            base = Path(temporary)
            executable = base / "synthetic"
            executable.write_text("not executed")
            executable.chmod(0o755)
            output = base / "evidence"
            output.mkdir()
            manifest = output / "binaries.json"
            manifest.write_bytes(b"original evidence")
            run = subprocess.run([sys.executable, str(HERE / "run.py"),
                "--driver", str(executable), "--binary", str(executable), "--module", str(executable),
                "--storage", str(executable), "--output", str(output)], capture_output=True, text=True)
            self.assertNotEqual(run.returncode, 0)
            self.assertIn("refusing to overwrite evidence", run.stderr)
            self.assertEqual(manifest.read_bytes(), b"original evidence")

if __name__ == "__main__": unittest.main()
