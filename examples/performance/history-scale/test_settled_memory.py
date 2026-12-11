"""Whole peer-tree peaks after a verified turn are attributed from one scan."""
from contextlib import redirect_stdout
import io
import json
from pathlib import Path
import sys
import tempfile
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import summarize


class SettledMemoryTests(unittest.TestCase):
    def sample(self, seq, parts, phase='round_settled_0', **extra):
        return dict(type='sample', phase=phase, sequence=seq, pss_kib=sum(parts), memory_incomplete_pids=[],
                    groups={name: dict(pss_kib=size, process_count=1) for name, size in
                            zip(('backend', 'modules', 'controller'), parts)}) | extra

    def test_first_tied_total_wins_and_moving_pages_are_never_added(self):
        peaks = {}
        for row in (self.sample(0, [120, 1, 1], 'round_start_0'),
                    self.sample(1, [60, 10, 5]), self.sample(2, [10, 65, 5]),
                    self.sample(3, [40, 35, 5]), self.sample(4, [0, 0, 5], 'teardown')):
            summarize.observe_settled_peak(peaks, row)
        self.assertEqual(peaks['round_settled_0']['sequence'], 2)
        self.assertEqual(peaks['round_settled_0']['pss_kib'], 80)
        self.assertEqual(peaks['round_settled_0']['groups'], dict(backend=10, modules=65, controller=5))
        self.assertIsNone(peaks['round_settled_0']['pss_file_kib'])
        self.assertEqual(peaks['teardown']['pss_kib'], 5)
        self.assertNotIn('round_start_0', peaks)

    def test_each_incomplete_or_mismatched_round_independently_suppresses_its_peak(self):
        for change in ({'memory_incomplete_pids': [1]}, {'memory_incomplete_pids': None},
                       {'pss_kib': 77}, {'groups': {}}):
            for last in (False, True):
                with self.subTest(change=change, last=last):
                    peaks = {}
                    valid = self.sample(0, [10, 10, 20])
                    rows = [valid, valid | change]
                    for row in (rows if last else reversed(rows)):
                        summarize.observe_settled_peak(peaks, row)
                    self.assertIsNone(peaks['round_settled_0'])
                    summarize.observe_settled_peak(peaks, self.sample(5, [10, 10, 10], 'round_settled_1'))
                    self.assertEqual(peaks['round_settled_1']['pss_kib'], 30)

    def test_cli_keeps_comparison_sides_separate_and_reports_missing_window(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            args = ['summarize.py', '--output', str(root/'comparison.md')]
            for n, side in enumerate(('before', 'after')):
                case = root/side
                case.mkdir()
                events = [dict(phase='round_settled', data={'round': 0}),
                          dict(phase='round_settled', data={'round': 1})]
                (case/'samples.jsonl').write_text(json.dumps(self.sample(
                    10+n, [1024, 1024*(2-n), 1024], private_kib=1024, swap_pss_kib=128))+'\n')
                report = case/'report.json'
                report.write_text(json.dumps(dict(status='passed', mode='agent-control', runs=[
                    dict(status='passed', repeat=0, path=str(case), peers=2,
                         messages_per_session=10, measurement={'events': events})])))
                args.extend([f'--active-{side}', str(report)])
            with patch.object(sys, 'argv', args), redirect_stdout(io.StringIO()):
                summarize.main()
            report = (root/'comparison.md').read_text()
            self.assertIn('| до | 0 | round_settled_0 | 10 | 4.00 | 1.00 | н/д |', report)
            self.assertIn('| после | 0 | round_settled_0 | 11 | 3.00 | 1.00 | н/д |', report)
            self.assertIn('round_settled_1: нет полной серии', report)
