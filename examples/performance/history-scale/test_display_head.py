import hashlib
import json
from pathlib import Path
import tempfile
import unittest
from types import SimpleNamespace
from unittest.mock import patch

from display_head import HEAD, display_head, require_state


class DisplayHeadTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        session = self.tmp.name
        self.work = session + "/workspace"
        self.sha = "a" * 64
        self.rev = {"session_seq": 5, "history_revision": 3}
        self.entry = dict(peer=1, session_dir=session, session_id="fixture", rows=12,
                          canonical_files={"journal.jsonl": self.sha}, seed_revision=self.rev.copy())
        self.key = dict(version=1,path=session,workspace=self.work,parent_session_id=None)
        source = dict(session=dict(session_id="fixture", key=json.dumps(self.key)),
                      revision=self.rev.copy(), snapshot_id="snapshot", content_sha256=self.sha)
        self.value = dict(format=3, source={"snapshot": source.copy()},revision=3, summary=dict(session_id="fixture",
                          session_dir=session, workspace_path=self.work,message_count=12, preview="secret synthetic"),
                          usage=dict(session_id="fixture"),conversation={"rows":12}, transcript={"rows":12})
        self.doc = dict(source=source, value=self.value)

    def save(self, tag=True):
        if tag:
            self.doc["etag"] = hashlib.sha256(json.dumps(self.value, ensure_ascii=False,sort_keys=True,
                                                       separators=(",", ":")).encode()).hexdigest()
        (Path(self.tmp.name)/HEAD).write_text(json.dumps(self.doc))

    def read(self):
        return display_head(self.entry, self.work)

    def test_absence_is_not_an_arbitrary_cache_file(self):
        (Path(self.tmp.name)/".storage-cache-other.json").write_text("{}")
        self.assertEqual(self.read()["status"], "head_absent")
        (Path(self.tmp.name)/HEAD).write_text("{}")
        self.assertEqual(self.read()["status"], "unverified")

    def test_bound_header_returns_no_payload_or_identifiers(self):
        self.save()
        receipt = self.read()
        self.assertEqual(receipt, dict(status="published_head", peer=1, revision=self.rev,
                         etag=self.doc["etag"], bytes=(Path(self.tmp.name)/HEAD).stat().st_size))
        self.assertNotIn("secret",json.dumps(receipt))
        self.assertNotIn(self.tmp.name,json.dumps(receipt))

    def test_compacted_head_checks_model_and_transcript_lengths_independently(self):
        self.entry.update(seed_compacted=True, model_history_rows=10)
        self.value["summary"]["message_count"] = 10
        self.value["conversation"]["rows"] = 10
        self.value["transcript"]["rows"] = 13
        self.save()
        self.assertEqual(self.read()["status"], "published_head")
        for section, field in (("summary", "message_count"), ("conversation", "rows"), ("transcript", "rows")):
            with self.subTest(section=section), patch.dict(self.value[section], {field: 12}):
                self.save()
                self.assertEqual(self.read()["status"], "unverified")

    def test_validly_retagged_wrong_seed_source_revision_or_shape_rejected(self):
        self.save()
        for obj,key,wrong in ((self.doc["source"],"content_sha256","b"*64),
                              (self.doc["source"]["session"],"key",json.dumps(dict(self.key,path="elsewhere"))),
                              (self.doc["source"],"revision",dict(history_revision=2,session_seq=5)),
                              (self.value["source"],"snapshot",{}),(self.value,"format",2),
                              (self.value["summary"],"message_count",13),(self.value["transcript"],"rows",True)):
            with self.subTest(key=key):
                old=obj[key]
                obj[key]=wrong
                self.save()
                self.assertEqual(self.read()["status"],"unverified")
                obj[key]=old

    def test_invalid_etag_or_truncated_or_duplicate_document_unverified(self):
        self.save()
        self.value["summary"]["preview"]="different"
        self.save(tag=False)
        self.assertEqual(self.read()["status"],"unverified")
        for bad in (b'{"value":', b'{"value":{}, "value":{},"source":{},"etag":"x"}'):
            (Path(self.tmp.name)/HEAD).write_bytes(bad)
            self.assertEqual(self.read()["status"],"unverified")

    def test_require_fails_closed_per_peer(self):
        absent=self.read()
        self.save()
        present=self.read()
        require_state("first",[absent])
        require_state("restart",[present])
        for cycle,receipts in (("first",[present]),("restart",[absent,present]),("restart",[])):
            with self.assertRaises(ValueError):
                require_state(cycle,receipts)

    def test_preexisting_head_stops_strict_case_before_first_spawn_and_preserves_receipt(self):
        import resume_idle
        self.save()
        case = Path(self.tmp.name)
        manifest = {"workspace": self.work, "entries": {"config": self.entry}}
        with (patch.object(resume_idle, "Tree"), patch.object(resume_idle, "Metrics"),
              patch.object(resume_idle, "classifier"), patch.object(resume_idle, "cleanup"),
              patch.object(resume_idle, "save_partial", return_value={}),
              patch.object(resume_idle.subprocess, "Popen") as spawn):
            with self.assertRaisesRegex(ValueError, "first requires head_absent"):
                resume_idle.run(SimpleNamespace(restart_head="require"), case, manifest)
        spawn.assert_not_called()
        result = json.loads((case / "measurement.json").read_bytes())
        self.assertEqual(result["display_heads"]["first"][0]["status"],"published_head")
        self.assertEqual(result["readiness"], {})
