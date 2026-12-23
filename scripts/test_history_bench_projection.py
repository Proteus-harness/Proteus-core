"""The provider view may be short, but it must name the exact archived fixture."""
import hashlib
import json
from pathlib import Path
import tempfile
import unittest

import history_bench as bench
import history_bench_seed as seed


class ProjectedOutput(unittest.TestCase):
    def test_density_varies_row_count_not_hidden_payload(self):
        size = 512 * 1024
        for groups in (64, 6400):
            with self.subTest(groups=groups):
                rows = seed.blocks(size, False, tool_groups=groups)
                self.assertEqual(next(rows)[1][0]["role"], "User")
                ids, total = set(), 0
                for key, (reason, call, output) in rows:
                    self.assertIn("Reasoning", reason["parts"][0]["payload"])
                    self.assertEqual(call["parts"][0]["payload"]["ToolCall"]["call"]["id"], output["tool_call_id"])
                    total += len(output["parts"][0]["payload"]["ToolResult"]["result"]["output"].encode())
                    ids.add(key)
                self.assertEqual((len(ids), total), (groups, size))

    def test_legacy_and_current_views(self):
        body = 'a' * 8192 + 'b' * 10000 + 'c' * 8192
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            meter = root / 'meter.json'
            meter.write_text('{}')
            self.assertEqual(bench.projected_output(root, body, 2), body)
            meter.write_text(json.dumps({'excerptedResults': 2}))
            self.assertEqual(bench.projected_output(root, body[:24576], 2), body[:24576])
            key = hashlib.sha256(b'proteus/ocm/output-v1\0' + body.encode()).hexdigest()[:24]
            archive = root / 'archive/blocks' / (key + '.txt')
            archive.parent.mkdir(parents=True)
            archive.write_text(body)
            text = bench.projected_output(root, body, 2)
            self.assertEqual(text.splitlines(), ['a' * 8192,
                             f'[OCM: middle omitted; original $PROTEUS_CONTEXT/archive/blocks/{key}.txt]',
                             'c' * 8192])
            with self.assertRaisesRegex(ValueError, 'missing recent'):
                bench.projected_output(root, body, 1)
            archive.write_text(body.replace('b', 'x'))
            with self.assertRaisesRegex(ValueError, 'incorrect archived'):
                bench.projected_output(root, body, 2)

    def test_sequential_reread_alternates_while_the_first_pair_is_hidden(self):
        body = 'a' * 8192 + 'b' * 12000 + 'c' * 8192
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            meter = root / 'meter.json'
            key = hashlib.sha256(b'proteus/ocm/output-v1\0' + body.encode()).hexdigest()[:24]
            archive = root / 'archive/blocks' / (key + '.txt')
            archive.parent.mkdir(parents=True)
            archive.write_text(body)
            meter.write_text(json.dumps({'excerptedResults': 1, 'recoveredRead': True}))
            short, whole = bench.projected_output(root, body, 2, 2)
            self.assertIn('middle omitted', short)
            self.assertEqual(whole, body)
            meter.write_text(json.dumps({'excerptedResults': 1, 'recoveredRead': False}))
            self.assertEqual(bench.projected_output(root, body, 2, 3), (whole, short))
            with self.assertRaisesRegex(ValueError, 'wrong read recovery'):
                bench.projected_output(root, body, 2, 2)
