"""Independent content-addressed schema-21 fixtures; never open user storage."""
import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

from journal import records, seed_summary
from test_harness import inline, message


def encode(value):
    return json.dumps(value, ensure_ascii=False, separators=(",", ":")).encode()


class SharedJournalTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.shared = self.root / "blobs/shared"
        self.shared.mkdir(parents=True)
        self.messages = [message(i) for i in range(33)]
        self.payload = dict(mutation="append", compaction=None, messages=self.messages)
        self.expanded = len(encode(self.payload))
        self.journal = self.root / "journal.jsonl"
        self.descriptor = self.pack(self.messages)

    def pack(self, messages):
        head = None
        for start in range(0, len(messages), 16):
            raw = encode(dict(previous=head, messages=messages[start:start+16]))
            head = hashlib.sha256(raw).hexdigest()
            (self.shared / (head + ".bin")).write_bytes(raw)
        return dict(head=head, count=len(messages), json_bytes=len(encode(messages)))

    def record(self, descriptor, expanded=None):
        row = inline("history_mutated", dict(self.payload, messages=descriptor), 1)
        row["message_sequence_bytes"] = self.expanded if expanded is None else expanded
        self.journal.write_bytes(encode(row) + b"\n")

    def test_canonical_utf8_journal_is_readable_in_ascii_locale(self):
        payload = {"description": "Привет 🦀"}
        self.journal.write_bytes(encode(inline("history_mutated", payload, 1)) + b"\n")
        run = subprocess.run(
            [sys.executable, "-X", "utf8=0", "-c",
             "import codecs, locale, sys; from journal import records\n"
             "if codecs.lookup(locale.getencoding()).name != 'ascii': sys.exit(77)\n"
             "assert next(records(sys.argv[1]))[1]['description'] == "
             "'\\u041f\\u0440\\u0438\\u0432\\u0435\\u0442 \\U0001f980'",
             str(self.root)],
            cwd=Path(__file__).parent,
            env={**os.environ, "LC_ALL": "C", "PYTHONCOERCECLOCALE": "0"},
        )
        if run.returncode == 77:
            self.skipTest("the C locale does not use ASCII on this platform")
        run.check_returncode()

    def test_inline_and_packed_give_identical_seed_and_packed_request(self):
        self.journal.write_bytes(encode(inline("history_mutated", self.payload, 1)) + b"\n")
        expected = seed_summary(self.root, 33, 1)
        self.record(self.descriptor)
        self.assertEqual(seed_summary(self.root, 33, 1), expected)
        # The request is a blob containing a sequence descriptor, not an inline array.
        body = dict(request=dict(messages=self.descriptor))
        raw = encode(body)
        sha = hashlib.sha256(raw).hexdigest()
        relative = "blobs/" + sha + ".json"
        (self.root / relative).write_bytes(raw)
        request = inline("model_request_recorded", {}, 2)
        request.update(message_sequence_bytes=len(encode(dict(request=dict(messages=self.messages)))),
                       payload=dict(storage="blob", bytes=len(raw), sha256=sha, relative_path=relative))
        with self.journal.open("ab") as output:
            output.write(encode(request) + b"\n")
        self.assertEqual(list(records(self.root))[1][1]["request"]["messages"], self.messages)

    def test_damaged_shape_count_sizes_and_link_do_not_pass(self):
        for desc, delta in ((dict(self.descriptor, count=32), 0),
                            (dict(self.descriptor, count=True), 0),
                            (dict(self.descriptor, json_bytes=self.descriptor["json_bytes"] + 1), 1),
                            (dict(self.descriptor, extra=True), 0),
                            (dict(self.descriptor, head="../" + "x" * 61), 0),
                            (self.descriptor, 1)):
            with self.subTest(descriptor=desc, delta=delta), self.assertRaises(ValueError):
                self.record(desc, self.expanded + delta)
                list(records(self.root))
        raw = (self.shared / (self.descriptor["head"] + ".bin")).read_bytes()
        for previous in (None, "f" * 64):
            node = json.loads(raw)
            node["previous"] = previous
            content = encode(node)
            head = hashlib.sha256(content).hexdigest()
            (self.shared / (head + ".bin")).write_bytes(content)
            self.record(dict(self.descriptor, head=head))
            with self.subTest(previous=previous), self.assertRaises((ValueError, FileNotFoundError)):
                list(records(self.root))
        self.record(self.descriptor)
        (self.shared / (self.descriptor["head"] + ".bin")).write_bytes(raw + b" ")
        with self.assertRaisesRegex(ValueError, "hash mismatch"):
            list(records(self.root))
