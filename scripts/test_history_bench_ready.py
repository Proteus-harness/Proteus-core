"""Core benchmark readiness is bounded for normal split pipe writes."""
import os
import select
import subprocess
import sys
import unittest
from unittest.mock import Mock, MagicMock, patch

import history_bench as bench


class CoreReadiness(unittest.TestCase):
    def open(self, script, timeout=2, limit=64 * 1024, *, wait_for_prefix=False):
        # Keep the production context manager and its cleanup: only replace
        # the Core executable with a real child emitting the readiness frame.
        subprocess_popen = subprocess.Popen
        children = []

        def start(_args, **kwargs):
            child = subprocess_popen([sys.executable, "-c", script], **kwargs)
            children.append(child)
            if wait_for_prefix:
                self.assertTrue(select.select([child.stdout], [], [], 2)[0])
            return child

        with (
            patch.object(bench, "CORE_READY_TIMEOUT", timeout, create=True),
            patch.object(bench, "CORE_READY_LIMIT", limit, create=True),
            patch.object(bench, "profile", return_value={}),
            patch.object(bench.probe, "sample", return_value={}),
            patch.object(bench.subprocess, "Popen", side_effect=start),
            patch.object(bench.Server, "post", return_value={}),
        ):
            wire = Mock()
            wire.snapshot.return_value = {}
            try:
                with bench.core({"core": "fixture"}, MagicMock(), os.environ.copy(),
                                os.getcwd(), "session", wire, 0) as started:
                    return started.origin
            finally:
                self.assertEqual(len(children), 1)
                self.assertIsNotNone(children[0].returncode)
                self.assertTrue(children[0].stdout.closed)

    def test_split_line_before_deadline(self):
        script = (
            'import os, time; os.write(1, b\'{"origin":\'); time.sleep(0.01); '
            'os.write(1, b\'"http://127.0.0.1:9"}\\n\')'
        )
        self.assertEqual(self.open(script), "http://127.0.0.1:9")

    def test_partial_line_must_complete_before_deadline(self):
        script = (
            'import os, time; os.write(1, b\'{"origin":\'); time.sleep(0.4); '
            'os.write(1, b\'"http://127.0.0.1:9"}\\n\')'
        )
        with self.assertRaisesRegex(TimeoutError, "Core readiness timeout"):
            self.open(script, timeout=0.1, wait_for_prefix=True)

    def test_empty_and_truncated_eof_are_distinct(self):
        with self.assertRaisesRegex(ValueError, "^Core exited before readiness$"):
            self.open("pass")
        # Even valid JSON does not acknowledge readiness without its delimiter.
        with self.assertRaisesRegex(ValueError, "^Core exited before completing readiness$"):
            self.open('import os; os.write(1, b\'{"origin":"http://127.0.0.1:9"}\')')

    def test_frame_limit_covers_missing_delimiter(self):
        script = 'import os; os.write(1, b\'{"origin":"http://127.0.0.1:9"}\\n\')'
        with self.assertRaisesRegex(ValueError, "^Core readiness frame is too large$"):
            self.open(script, limit=16)


if __name__ == "__main__":
    unittest.main()
