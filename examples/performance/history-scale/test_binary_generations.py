"""Republishing a ready bundle must not turn a mixed benchmark into a pass."""
import contextlib
import io
import json
import shutil
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

import resume_idle
import run


class BinaryGenerations(unittest.TestCase):
    def test_only_an_unchanged_measured_generation_can_pass(self):
        for changed in (False, True):
            with self.subTest(changed=changed), tempfile.TemporaryDirectory() as temporary:
                base = Path(temporary)
                argv = ["run", "--messages", "1", "--peers", "1", "--repeats", "1",
                        "--output", str(base / "result")]
                for name in ("binary", "module", "storage", "seeder"):
                    path = base / name
                    path.write_bytes(b"same bytes")
                    path.chmod(0o755)
                    argv.extend(["--" + name, str(path)])

                def case(_args, _fixtures, path, _rows):
                    path.mkdir()
                    return {}

                def verification(_args, case, *_rest):
                    if changed:
                        staged = base / "next"
                        shutil.copy2(base / "storage", staged)
                        staged.replace(base / "storage")
                    (case / "verification.json").write_text("{}")

                with (patch.object(sys, "argv", argv),
                      patch.object(run, "prepare_fixtures", return_value={}),
                      patch.object(run, "prepare_case", side_effect=case),
                      patch.object(resume_idle, "run", return_value={}),
                      patch.object(run, "run_verifier", side_effect=verification),
                      contextlib.redirect_stdout(io.StringIO())):
                    self.assertEqual(run.main(), int(changed))
                result = json.loads((base / "result/report.json").read_text())
                self.assertEqual(result["status"], "failed" if changed else "passed")
                if changed:
                    self.assertIn("executable changed during benchmark: storage",
                                  result["runs"][0]["error"])


if __name__ == "__main__":
    unittest.main()
