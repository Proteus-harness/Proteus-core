"""Exercise the read-only CLI; differently compacted HTTP workloads are not repeats."""
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest


class IdleComparisonTests(unittest.TestCase):
    def test_same_row_count_does_not_pool_different_journals(self):
        with tempfile.TemporaryDirectory() as scratch:
            work = Path(scratch)
            cmd = [sys.executable, str(Path(__file__).resolve().parents[1]/'summarize.py')]
            # Identical total padding, no padding with stored requests, no
            # requests, longer rows, and a legacy report are distinct workloads.
            for i, shape in enumerate([(1, 1, 64), (1, 2, 32), (1, 2, 0), (1, 0, 0),
                                       (4, 0, 0), (), (1, 1, 64), ()], 1):
                row = dict(mode='resume-idle', status='passed', messages_per_session=64,
                           peers=1, history_mode='full', instrumentation='untraced',
                           measurement=dict(sampled_peak_pss_swap_kib=i*1024,
                                            readiness=dict(first=dict(all_snapshots_ready_ms=i))))
                if shape:
                    row['text_repeats'], row['seed_model_requests'], row['request_payload_kib'] = shape
                path = work/f'{i}.json'
                path.write_text(json.dumps(row if i % 2 else {'runs': [row]}))
                cmd.extend(['--idle-before', str(path)])
            output = work/'comparison.md'
            subprocess.run(cmd+['--output', str(output)], check=True, capture_output=True)
            lines = output.read_text().splitlines()
            peaks = [line for line in lines if ': пик всего кейса | до |' in line]
            times = [line for line in lines if ': first | all_snapshots_ready_ms' in line]
            self.assertEqual((len(peaks), len(times)), (7, 7))
            self.assertEqual(sum(' | 1 | ' in line for line in peaks), 6)
            for group in (peaks, times):
                self.assertTrue(any('запросов 1, добавка 64' in line and
                                    '4.00 [1.00–7.00]' in line for line in group))
                for i in (6, 8):
                    self.assertTrue(any('запросов н/д' in line and f'{i}.json' in line
                                        and f'{i}.00' in line for line in group))

    def test_comparison_and_readiness_use_the_recorded_history_shape(self):
        with tempfile.TemporaryDirectory() as scratch:
            work = Path(scratch)
            cmd = [sys.executable, str(Path(__file__).resolve().parents[1]/'summarize.py')]
            # The visible history is always 1000; model history and its journal
            # representation vary. Legacy data with no mode is not known full.
            def row(peak, **shape):
                return dict(status='passed', messages_per_session=1000, peers=1,
                            measurement=dict(sampled_peak_pss_swap_kib=peak, readiness=dict(
                                first=dict(all_snapshots_ready_ms=peak))), **shape)

            before = [row(320, history_mode='full', model_history_rows=1000),
                      row(192, history_mode='compacted_tail', model_history_rows=64),
                      row(224, history_mode='compacted_tail', model_history_rows=1000), row(208)]
            after = [row(192), row(192)]
            original = {}
            for side, rows in [('before', before), ('after', after)]:
                report = dict(status='passed', mode='resume-idle', runs=rows)
                if side == 'after':  # Older per-case shape can be declared by the parent.
                    report.update(history_mode='compacted_tail', model_history_rows=64)
                path = work/(side+'.json')
                path.write_text(json.dumps(report))
                original[path] = path.read_bytes()
                cmd.extend(['--idle-'+side, str(path)])
            output = work/'comparison.md'
            subprocess.run(cmd+['--output', str(output)], check=True, capture_output=True)
            lines = output.read_text().splitlines()
            peaks = [line.split(' | ') for line in lines if ': пик всего кейса |' in line]
            self.assertEqual(len(peaks), 8)  # four workloads × two sides
            for mode, count, side, n, value in [('full',1000,'до',1,'0.31'),
                ('full',1000,'после',0,'н/д'), ('compacted_tail',64,'до',1,'0.19'),
                ('compacted_tail',64,'после',2,'0.19 [0.19–0.19]'),
                ('compacted_tail',1000,'до',1,'0.22'), ('н/д','н/д','до',1,'0.20')]:
                label = f'model history {count} ({mode})'
                matched = [r for r in peaks if label in r[0] and r[1] == side]
                self.assertEqual(len(matched), 1)
                self.assertEqual((int(matched[0][2]),matched[0][-2]),(n,value))
                self.assertTrue(any(label in line and ': first | all_snapshots_ready_ms' in line
                                    for line in lines))
            self.assertEqual({path:path.read_bytes() for path in original}, original)


if __name__ == '__main__':
    unittest.main()
