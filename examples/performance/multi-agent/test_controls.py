"""Synthetic identity and evidence guards; never signal an existing process."""
import importlib.util
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

HERE = Path(__file__).resolve().parent
spec = importlib.util.spec_from_file_location("legacy_proc", HERE / "proc.py")
proc = importlib.util.module_from_spec(spec)
spec.loader.exec_module(proc)

sys.path.insert(0, str(HERE))
from run import verified_journals


class ControlsTests(unittest.TestCase):
    def test_canonical_journal_and_runtime_results_must_agree(self):
        with tempfile.TemporaryDirectory(dir=HERE) as temporary:
            work = Path(temporary)
            journal = work / "config/sessions/peer/journal.jsonl"
            journal.parent.mkdir(parents=True)
            key = ("session", "thread", "turn")
            expected = "SYNTHETIC_PAYLOAD_abc"
            answer = f"Fake final answer after tool result:\n{expected}"
            common = dict(session_id=key[0], thread_id=key[1], turn_id=key[2])
            opened = dict(common, kind="turn_opened")
            settled = dict(common, kind="turn_settled", payload=dict(storage="inline",
                value=dict(status="success", error=None, output=dict(text=answer))))
            source = "".join(json.dumps(entry) + "\n" for entry in (opened, settled))
            journal.write_text(source)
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
            self.assertEqual(verified_journals(work, observations, 1, 1, expected)[0]["recorded_round_trips"], 1)
            self.assertEqual(journal.read_text(), source)
            with self.assertRaisesRegex(AssertionError, "unexpected model/tool/turn sequence"):
                verified_journals(work, {("other", *key[1:]): events}, 1, 1, expected)
            events[2][1]["result"]["output"] = "incorrect"
            with self.assertRaisesRegex(AssertionError, "incorrect tool payload"):
                verified_journals(work, observations, 1, 1, expected)
            events[2][1]["result"]["output"] = expected
            events[-1][1]["output"]["text"] = "incorrect"
            with self.assertRaisesRegex(AssertionError, "incorrect final answer"):
                verified_journals(work, observations, 1, 1, expected)
            settled["payload"]["value"]["output"]["text"] = "incorrect"
            journal.write_text(json.dumps(opened) + "\n" + json.dumps(settled) + "\n")
            with self.assertRaisesRegex(AssertionError, "incorrect persisted answer"):
                verified_journals(work, observations, 1, 1, expected)
            journal.write_text(source + source.splitlines(keepends=True)[-1])
            events[-1][1]["output"]["text"] = answer
            with self.assertRaisesRegex(AssertionError, "settlement without one open turn"):
                verified_journals(work, observations, 1, 1, expected)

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
