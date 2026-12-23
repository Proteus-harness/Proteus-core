"""Small self-contained checks; no existing user process is sampled."""
import json
import os
from pathlib import Path
import signal
import subprocess
import sys
import tempfile
import time
import unittest
from unittest.mock import patch

if __package__:
    from .proc_sampler import Recorder, Tree, tree_pids
else:
    from proc_sampler import Recorder, Tree, tree_pids


class SamplerTests(unittest.TestCase):
    def test_descendant_census_scans_once_even_for_a_deep_tree(self):
        class Census(dict):
            scans = 0

            def items(self):
                self.scans += 1
                return super().items()

        current = Census({pid: {"parent": pid - 1} for pid in range(100, 612)})
        current[100]["parent"] = 611  # A mixed snapshot can form a cycle.
        current[900] = {"parent": 901}
        self.assertEqual(tree_pids(current, [100, 300]), set(range(100, 612)))
        self.assertEqual(current.scans, 1)

    def fake_process(self, proc, pid, parent, start, rss, pss, cpu=0):
        path = proc / str(pid)
        path.mkdir(exist_ok=True)
        fields = ["0"] * 22
        fields[0], fields[1], fields[11], fields[12], fields[19] = "S", str(parent), str(cpu), "0", str(start)
        (path / "stat").write_text(f"{pid} (name with ) parens) " + " ".join(fields))
        (path / "smaps_rollup").write_text(f"Rss: {rss} kB\nPss: {pss} kB\nSwapPss: 2 kB\nPrivate_Clean: 3 kB\nPrivate_Dirty: 4 kB\n")
        (path / "io").write_text("read_bytes: 10\nwrite_bytes: 20\nrchar: 30\nwchar: 40\n")
        (path / "status").write_text("VmHWM: 10000 kB\nThreads: 1\n")
        (path / "cmdline").write_bytes(b"/test/fake-backend\0")

    def test_subject_classification_survives_loss_of_exe_at_teardown(self):
        with tempfile.TemporaryDirectory(dir=Path(__file__).parent) as temporary:
            proc = Path(temporary)
            (proc / "uptime").write_text("1000.0 0\n")
            self.fake_process(proc, 100, 1, 100, 100, 80)
            self.fake_process(proc, 101, 100, 200, 200, 100, 50)
            executable = proc / "101/exe"
            tree = Tree(100, proc=proc, classifier=lambda row: "backend" if row["exe"] else "controller")
            tree.sample()
            self.assertEqual(tree.last[(101, 200)]["group"], "controller")
            executable.symlink_to("/synthetic/backend")
            tree.sample()
            self.assertEqual(tree.last[(101, 200)]["group"], "backend")
            executable.unlink()
            self.fake_process(proc, 101, 100, 200, 0, 0, 75)
            tree.sample()
            row = tree.last[(101, 200)]
            self.assertEqual(row["group"], "backend")
            self.assertEqual(row["cpu_ticks"], 75)

    def test_retained_children_reuse_and_simultaneous_peaks(self):
        with tempfile.TemporaryDirectory(dir=Path(__file__).parent) as temporary:
            proc = Path(temporary)
            (proc / "uptime").write_text("1000.0 0\n")
            self.fake_process(proc, 100, 1, 100, 100, 80)
            self.fake_process(proc, 101, 100, 200, 200, 100)
            tree = Tree(100, proc=proc)
            first = tree.sample("first")
            self.assertEqual(first["rss_kib"], 300)
            self.assertEqual(first["pss_swap_kib"], 184)
            self.assertEqual(first["groups"]["backend"]["process_count"], 1)
            self.fake_process(proc, 100, 1, 100, 150, 120, 2)
            self.fake_process(proc, 101, 100, 200, 100, 50, 4)
            second = tree.sample("second")
            self.assertEqual(second["interval_counters"]["cpu_ticks"], 6)
            self.assertEqual(tree.totals()["sampled_simultaneous_peaks_kib"]["rss_kib"], 300)
            # Reparent the discovered child; the original root disappears.
            for item in (proc / "100").iterdir():
                item.unlink()
            (proc / "100").rmdir()
            self.fake_process(proc, 101, 1, 200, 100, 50, 5)
            self.assertEqual(tree.sample()["process_count"], 1)
            # A reused root PID and a reused retained-child PID are not owned.
            self.fake_process(proc, 100, 1, 999, 999, 999)
            self.fake_process(proc, 101, 100, 999, 999, 999)
            self.fake_process(proc, 102, 100, 999, 999, 999)
            final = tree.sample()
            self.assertEqual(final["process_count"], 0)
            self.assertEqual(final["rss_kib"], 0)
            self.assertEqual(tree.totals()["observed_processes"], 2)
            self.assertEqual(tree.totals()["cpu_ticks"], 7)

    def test_pss_breakdown_requires_coverage_and_distinguishes_zero(self):
        with tempfile.TemporaryDirectory() as directory:
            proc = Path(directory)
            (proc / "uptime").write_text("1000.0 0\n")
            self.fake_process(proc, 100, 1, 100, 100, 80)
            self.fake_process(proc, 101, 100, 200, 200, 100)
            tree = Tree(100, proc=proc)
            for pid, anon, file in ((100, 75, 5), (101, 70, 30)):
                with (proc / str(pid) / "smaps_rollup").open("a") as rollup:
                    rollup.write(f"Pss_Anon: {anon} kB\nPss_File: {file} kB\nPss_Shmem: 0 kB\n")
            sample = tree.sample()
            self.assertEqual((sample["pss_anon_kib"], sample["pss_file_kib"], sample["pss_shmem_kib"]),
                             (145, 35, 0))
            self.fake_process(proc, 101, 100, 200, 200, 100)
            sample = tree.sample()
            self.assertIsNone(sample["pss_anon_kib"])
            self.assertEqual(sample["pss_kib"], 180)
            self.assertEqual(sample["groups"]["gui"]["pss_file_kib"], 5)

    def test_clean_page_sharing_is_reported_without_changing_rss_or_coverage(self):
        with tempfile.TemporaryDirectory() as directory:
            proc = Path(directory)
            self.fake_process(proc, 100, 1, 100, 256, 256)
            self.fake_process(proc, 101, 100, 200, 64, 64)
            tree = Tree(100, proc=proc)

            def clean(pid, size, pss, private, shared):
                values = {"Rss": size, "Pss": pss, "SwapPss": 0,
                          "Pss_Anon": 0, "Pss_File": pss, "Pss_Shmem": 0,
                          "Private_Clean": private, "Private_Dirty": 0}
                if shared is not None:
                    values["Shared_Clean"] = shared
                (proc / str(pid) / "smaps_rollup").write_text(
                    "".join(f"{key}: {value} kB\n" for key, value in values.items()))

            clean(100, 256, 256, 256, 0)
            clean(101, 64, 64, 64, 0)
            with Recorder(tree, proc / "samples.jsonl") as recorder:
                before = recorder.sample()
                clean(100, 256, 128, 0, 256)
                after = recorder.sample()
                clean(100, 256, 128, 0, None)  # Field unavailable, not zero.
                missing = recorder.sample()
            self.assertEqual((before["rss_kib"], after["rss_kib"]), (320, 320))
            self.assertEqual((before["pss_file_kib"], after["pss_file_kib"]), (320, 192))
            self.assertEqual((before["private_clean_kib"], after["private_clean_kib"]), (320, 64))
            self.assertEqual((before["shared_clean_kib"], after["shared_clean_kib"]), (0, 256))
            self.assertEqual(after["groups"]["backend"]["shared_clean_kib"], 0)
            self.assertEqual(after["groups"]["gui"]["shared_clean_kib"], 256)
            self.assertIsNone(missing["shared_clean_kib"])
            self.assertIsNone(missing["groups"]["gui"]["shared_clean_kib"])
            self.assertEqual(missing["groups"]["backend"]["shared_clean_kib"], 0)
            self.assertEqual((missing["pss_kib"], missing["memory_incomplete_pids"]), (192, []))
            persisted = [json.loads(line) for line in (proc / "samples.jsonl").read_text().splitlines()]
            self.assertEqual([row["shared_clean_kib"] for row in persisted[:3]], [0, 256, None])

    def test_jsonl_markers_and_missing_memory(self):
        with tempfile.TemporaryDirectory(dir=Path(__file__).parent) as temporary:
            proc = Path(temporary)
            (proc / "uptime").write_text("1000.0 0\n")
            self.fake_process(proc, 100, 1, 100, 100, 80)
            (proc / "100" / "smaps_rollup").unlink()
            tree = Tree(100, proc=proc)
            with Recorder(tree, proc / "test.jsonl") as recorder:
                recorder.mark("startup", fixture=5000)
                event = recorder.sample()
                self.assertEqual(event["memory_incomplete_pids"], [100])
            events = [json.loads(line) for line in (proc / "test.jsonl").read_text().splitlines()]
            self.assertEqual([event["type"] for event in events], ["phase", "sample", "summary"])
            self.assertEqual(events[1]["phase"], "startup")

    def test_command_line_remains_available_only_in_live_samples(self):
        with tempfile.TemporaryDirectory() as temporary:
            proc = Path(temporary)
            for pid, parent in [(100, 1), (101, 100)]:
                self.fake_process(proc, pid, parent, 100, 100, 80)
                (proc / str(pid) / "cmdline").write_bytes(b"/test/backend\0--token\0fixture-secret\0")
            output = proc / "samples.jsonl"
            with Recorder(Tree(100, proc=proc), output) as recorder:
                live = recorder.sample()
            self.assertTrue(all(row["argv"][-1] == "fixture-secret" for row in live["processes"]))
            saved = output.read_text()
            self.assertNotIn("fixture-secret", saved)
            sample = json.loads(saved.splitlines()[0])
            self.assertEqual(len(sample["processes"]), 2)
            self.assertTrue(all("argv" not in row for row in sample["processes"]))
            self.assertEqual(sample["groups"], live["groups"])

    def test_live_synthetic_reparent_and_exit(self):
        # 8 MiB in the root + 8 MiB in its child, no application or GUI launch.
        child_code = "import time; data=bytearray(8*1024*1024); print('child_ready', flush=True); time.sleep(30)"
        parent_code = (
            "import subprocess, sys, time; data=bytearray(8*1024*1024); "
            f"child=subprocess.Popen([sys.executable, '-u', '-c', {child_code!r}]); "
            "print('parent_ready', child.pid, flush=True); time.sleep(30)"
        )
        process = subprocess.Popen([sys.executable, "-u", "-c", parent_code], stdout=subprocess.PIPE, text=True)
        child_pid = None
        try:
            for _ in range(2):
                line = process.stdout.readline()
                if line.startswith("parent_ready"):
                    child_pid = int(line.split()[1])
            self.assertIsNotNone(child_pid)
            tree = Tree(process.pid)
            initial = tree.sample()
            self.assertEqual(initial["process_count"], 2)
            self.assertFalse(initial["memory_incomplete_pids"])
            self.assertGreater(initial["pss_kib"], 16 * 1024)
            process.terminate()
            process.wait(timeout=5)
            orphan = tree.sample()
            self.assertEqual([row["pid"] for row in orphan["processes"]], [child_pid])
            os.kill(child_pid, signal.SIGTERM)
            deadline = time.monotonic() + 2
            while time.monotonic() < deadline:
                ended = tree.sample()
                if ended["rss_kib"] == 0:
                    break
                time.sleep(0.01)
            self.assertEqual(ended["rss_kib"], 0)
            self.assertEqual(ended["pss_swap_kib"], 0)
        finally:
            if process.poll() is None:
                process.kill()
                process.wait(timeout=5)
            if child_pid is not None:
                try:
                    os.kill(child_pid, signal.SIGTERM)
                except ProcessLookupError:
                    pass
            process.stdout.close()

    def test_records_owned_identity_lost_between_census_and_observation(self):
        with tempfile.TemporaryDirectory() as temporary:
            proc = Path(temporary)
            (proc / "uptime").write_text("1000.0 0\n")
            self.fake_process(proc, 100, 1, 100, 100, 80)
            self.fake_process(proc, 101, 100, 200, 200, 100)
            tree = Tree(100, proc=proc)
            with (proc / "100" / "smaps_rollup").open("a") as rollup:
                rollup.write("Shared_Clean: 16 kB\n")
            observe = tree._observe

            def observe_after_pid_reuse(pid, start_ticks):
                if pid == 101:
                    self.fake_process(proc, 101, 100, 999, 999, 999)
                return observe(pid, start_ticks)

            with patch.object(tree, "_observe", side_effect=observe_after_pid_reuse):
                sample = tree.sample()
            self.assertEqual(sample["memory_unobserved_owned"], [{"pid": 101, "start_ticks": 200}])
            self.assertEqual(sample["memory_incomplete_pids"], [101])
            self.assertIsNone(sample["shared_clean_kib"])
            self.assertEqual(sample["groups"]["gui"]["shared_clean_kib"], 16)
            self.assertEqual(sample["rss_kib"], 100)

    def test_transient_io_failure_does_not_inflate_next_interval(self):
        with tempfile.TemporaryDirectory(dir=Path(__file__).parent) as temporary:
            proc = Path(temporary)
            (proc / "uptime").write_text("1000.0 0\n")
            self.fake_process(proc, 100, 1, 100, 100, 80)
            tree = Tree(100, proc=proc)
            tree.sample()
            (proc / "100" / "io").unlink()
            tree.sample()
            self.assertEqual(tree.totals()["read_bytes"], 10)
            (proc / "100" / "io").write_text("read_bytes: 100\nwrite_bytes: 200\n")
            recovery = tree.sample()
            self.assertEqual(recovery["interval_counters"]["read_bytes"], 0)
            self.assertIn("read_bytes", recovery["processes"][0]["counter_missing_baselines"])
            self.assertEqual(tree.totals()["read_bytes"], 100)


if __name__ == "__main__":
    unittest.main()
