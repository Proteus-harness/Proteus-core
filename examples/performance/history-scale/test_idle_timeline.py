"""Existing sampler evidence, no GUI, clock sleeps, model or network required."""
import json
from pathlib import Path
import subprocess
import sys
from tempfile import TemporaryDirectory
import unittest

from idle_timeline import SECOND, timeline


def mark(seconds, phase='resident_idle'):
    return dict(type='phase', phase=phase, monotonic_ns=round(seconds * SECOND))


def sample(seconds, pss, phase='resident_idle', **extra):
    return (dict(type='sample', phase=phase, monotonic_ns=round(seconds * SECOND), sequence=1,
                 pss_kib=pss, private_kib=pss-1, swap_pss_kib=0, memory_incomplete_pids=[],
                 groups={'backend': dict(pss_kib=pss-4, process_count=2),
                         'controller': dict(pss_kib=4, process_count=1)}) | extra)


class IdleTimelineTests(unittest.TestCase):
    def test_uses_observed_age_not_previous_sample_or_median(self):
        points = timeline([mark(100), sample(104.99, 991), sample(105.2, 150),
                           sample(105.8, 450), sample(115.5, 100), sample(130, 40)],
                          'agent-control')['resident_idle']
        self.assertEqual([p['pss_kib'] for p in points.values()], [150, 100, 40])
        self.assertEqual(points[5]['observed_age_s'], 5.2)
        self.assertEqual(points[15]['groups']['backend'], dict(pss_kib=96, process_count=2))
        self.assertEqual(points[15]['swap_pss_kib'], 0)
        self.assertIsNone(points[15]['pss_anon_kib'])

    def test_uses_no_fallback_for_missing_late_and_incomplete_scan(self):
        for invalid, expected in [({'memory_incomplete_pids': [7]}, 'incomplete'),
                                  ({'groups': {}}, 'inconsistent_groups'),
                                  ({'pss_kib': 17}, 'inconsistent_groups')]:
            with self.subTest(invalid=invalid):
                row = sample(15.1, 32) | invalid
                points = timeline([mark(0), sample(6.01, 100), row, sample(15.3, 20),
                                   mark(25, 'teardown'), sample(30.01, 40)],
                                  'agent-control')['resident_idle']
                self.assertEqual([p['status'] for p in points.values()],
                                 ['sampling_gap', expected, 'not_reached'])
                self.assertTrue(all('pss_kib' not in p for p in points.values()))

    def test_first_and_restart_are_separate_and_require_explicit_markers(self):
        first, restart = 'first_resident_idle', 'restart_resident_idle'
        rows = [sample(5.1, 100, first), mark(10, first), sample(15.99, 28, first),
                mark(21, 'first_teardown'), sample(25.2, 180, first),
                mark(30, restart), sample(35, 32, restart)]
        result = timeline(rows, 'resume-idle')
        self.assertEqual(result[first][5]['pss_kib'], 28)
        self.assertEqual(result[first][15]['status'], 'not_reached')
        self.assertEqual(result[restart][5]['pss_kib'], 32)
        self.assertEqual(timeline([rows[0]], 'resume-idle')[first][5]['status'], 'no_marker')
        with self.assertRaisesRegex(ValueError, 'duplicate'):
            timeline([mark(1, first), mark(10, first)], 'resume-idle')

    def test_cli_is_read_only_and_rejects_incomplete_run(self):
        with TemporaryDirectory() as td:
            case = Path(td)
            reports = case/'report.json'
            samples = case/'samples.jsonl'
            reports.write_text(json.dumps({'status': 'passed', 'mode': 'agent-control', 'repeat': 2}))
            samples.write_text('\n'.join(map(json.dumps, [mark(8), sample(13, 120)])))
            cli = [sys.executable, str(Path(__file__).with_name('idle_timeline.py')), str(case)]
            original = {p: p.read_bytes() for p in (reports, samples)}
            out = subprocess.run(cli, capture_output=True, text=True, check=True)
            self.assertEqual(json.loads(out.stdout)['idle_age_seconds']['resident_idle']['5']['pss_kib'], 120)
            self.assertEqual({p: p.read_bytes() for p in case.iterdir()}, original)
            reports.write_text(json.dumps({'status': 'failed', 'mode': 'agent-control'}))
            out = subprocess.run(cli, capture_output=True, text=True)
            self.assertNotEqual(out.returncode, 0)
            self.assertEqual(out.stdout, '')
