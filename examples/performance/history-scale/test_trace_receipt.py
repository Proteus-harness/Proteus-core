"""Close the fake-success path for --memory-trace without running a product binary."""
from contextlib import redirect_stdout
import io
import json
from pathlib import Path
import sys
import tempfile
import unittest
from unittest.mock import patch

import run
from measurement import memory_trace_receipt
sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import summarize


def probe(pid):
    return dict(id=1, scope_id=None, parent_scope_id=None, pid=pid, elapsed_us=5,
                wall_time_ns=1, event="point", phase="startup.http.launch.ready",
                rss_bytes=1, vm_hwm_bytes=2, glibc_allocator_totals_proxy=None, counts={})


class TraceReceiptTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.trace = self.root / "memory-trace.jsonl"
        self.ready = {k: dict(peers=[dict(pid=i, start_ticks=i+20)])
                      for k, i in (("first", 1), ("restart", 2))}
        self.sample = dict(type="sample", processes=[
            dict(group="backend", pid=i, start_ticks=i+20) for i in (1, 2)])
        (self.root / "samples.jsonl").write_text(json.dumps(self.sample) + "\n")

    def append(self, *rows):
        with self.trace.open("a") as stream:
            for row in rows:stream.write(json.dumps(row) + "\n")

    def test_missing_stale_foreign_incomplete_or_content_rows_not_proof(self):
        with self.assertRaisesRegex(ValueError, "memory-diagnostics feature"):
            memory_trace_receipt(self.trace, 0, self.root, self.ready)
        self.append(probe(1), probe(2))
        offset = self.trace.stat().st_size
        for group in ([], [probe(1)], [probe(9)], [probe(1), dict(probe(2), event="sample")],
                      [dict(probe(1), message="payload")], [dict(probe(1), counts={"rows":"payload"})]):
            self.trace.write_bytes(self.trace.read_bytes()[:offset])
            self.append(*group)
            with self.subTest(group=group), self.assertRaises(ValueError):
                memory_trace_receipt(self.trace, offset, self.root, self.ready)
        self.trace.write_bytes(self.trace.read_bytes()[:offset])
        self.append(probe(2), probe(1))
        value = memory_trace_receipt(self.trace, offset, self.root, self.ready)
        self.assertEqual((value["offset_bytes"], value["bytes"], value["records"], value["backends"]),
                         (offset, offset, 2, 2))
        self.assertNotIn("startup", json.dumps(value))

    def test_pid_reuse_and_hidden_duplicate_key_fail_closed(self):
        row = json.dumps(probe(1)).replace('"counts": {}', '"counts": "secret", "counts": {}')
        self.trace.write_text(row + "\n")
        with self.assertRaisesRegex(ValueError, "invalid memory trace JSON"):
            memory_trace_receipt(self.trace, 0, self.root)
        self.trace.unlink()
        self.append(dict(probe(1), phase="other.point"), dict(probe(2), phase="other.point"))
        self.assertTrue(memory_trace_receipt(self.trace, 0, self.root)["validated"])
        self.sample["processes"].append(dict(group="backend", pid=1, start_ticks=999))
        (self.root / "samples.jsonl").write_text(json.dumps(self.sample) + "\n")
        with self.assertRaisesRegex(ValueError, "reused backend"):
            memory_trace_receipt(self.trace, 0, self.root)

    def test_main_reports_failed_request_even_when_synthetic_case_passed(self):
        import resume_idle
        executable = Path(sys.executable).resolve()
        storage = self.root / "storage"
        storage.write_text("#!/bin/sh\nexit 1\n")
        storage.chmod(0o755)
        for traced in (False, True):
            out = self.root / ("trace" if traced else "plain")
            argv = ["run.py", "--binary", str(executable), "--storage", str(storage),
                    "--module", str(executable), "--seeder", str(executable),
                    "--output", str(out), "--messages", "1", "--peers", "1", "--repeats", "1"]
            if traced: argv.append("--memory-trace")
            # CLI accepts the real executable paths; only product/seed/verification are inert.
            def prepare(args, fixtures, case, rows):
                case.mkdir()
                (case / "samples.jsonl").write_text(json.dumps(self.sample)+"\n")
                return {}
            def verify(args, case, *rest):
                (case / "verification.json").write_text("[]")
            with (patch.object(sys, "argv", argv), patch.object(run, "prepare_fixtures", return_value={}),
                  patch.object(run, "prepare_case", prepare), patch.object(run, "run_verifier", verify),
                  patch.object(resume_idle, "run", return_value=dict(status="measured", readiness=self.ready)),
                  redirect_stdout(io.StringIO())):
                status = run.main()
            row = json.loads((out / "report.json").read_text())["runs"][0]
            self.assertEqual((status, row["status"], row["instrumentation"]),
                             (1, "failed", "memory-trace") if traced else (0, "passed", "untraced"))
            self.assertEqual(row["verification"], [])
            if traced: self.assertIn("feature", row["error"])

    def test_summary_does_not_pool_instrumented_and_plain_rows(self):
        sample = dict(status="passed", mode="resume-idle", peers=1, messages_per_session=1,
                      measurement=dict(sampled_peak_pss_swap_kib=42))
        path, out = self.root/"report.json", self.root/"comparison.md"
        path.write_text(json.dumps(dict(runs=[
            dict(sample, instrumentation="memory-trace"), dict(sample, instrumentation="untraced"), sample])))
        with (patch.object(sys, "argv", ["summarize.py", "--idle-before", str(path), "--output", str(out)]),
              redirect_stdout(io.StringIO())):
            summarize.main()
        text = out.read_text()
        for label in ("диагностическая трассировка", "без трассировки", "режим трассировки не указан"):
            self.assertIn(label + ": пик всего кейса | до | 1 |", text)
