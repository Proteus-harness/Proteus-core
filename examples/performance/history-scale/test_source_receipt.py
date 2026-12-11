"""The history-scale observer changes the measurement; an offline report does not."""
from pathlib import Path
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch

import run


class SourceReceiptTests(unittest.TestCase):
    def test_runtime_and_sampler_not_neighboring_offline_or_unit_scripts(self):
        with TemporaryDirectory() as directory:
            root = Path(directory)
            here = root/'examples/performance/history-scale'
            # Mirror filenames from this checkout, without executing copied code.
            for source in [*run.HERE.glob('*.py'), run.HERE.parent/'common/proc_sampler.py',
                           run.HERE.parent/'multi-agent/driver.rs']:
                target = root/source.relative_to(run.ROOT)
                target.parent.mkdir(parents=True, exist_ok=True)
                target.write_bytes(source.read_bytes())
            key = 'examples/performance/common/proc_sampler.py'
            sampler = root/key
            with patch.object(run, 'HERE', here), patch.object(run, 'ROOT', root):
                base = run.measurement_source_hashes('resume-idle')
                self.assertEqual(base[key], run.digest(sampler))
                self.assertIn('examples/performance/history-scale/display_head.py', base)
                for name in ('test_source_receipt.py', 'clone_read.py', 'idle_timeline.py'):
                    (here/name).write_text('unrelated change')
                self.assertEqual(run.measurement_source_hashes('resume-idle'), base)
                active = run.measurement_source_hashes('agent-control')
                self.assertIn('examples/performance/multi-agent/driver.rs', active)
                self.assertIn('examples/performance/history-scale/ui_probe.py', active)
                self.assertNotIn('examples/performance/history-scale/resume_idle.py', active)
                self.assertNotIn('examples/performance/multi-agent/driver.rs', base)
                sampler.write_bytes(sampler.read_bytes()+b'\n# altered observation implementation\n')
                for mode, baseline in [('resume-idle', base), ('agent-control', active)]:
                    actual = run.measurement_source_hashes(mode)
                    self.assertEqual({k for k in actual if actual[k] != baseline[k]}, {key})
