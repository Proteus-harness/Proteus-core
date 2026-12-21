"""Exercise fixture checkout publication with real local Git repositories."""
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
import subprocess
import tempfile
from threading import Barrier
import unittest
from unittest.mock import patch

import sources


class FixtureCheckoutRace(unittest.TestCase):
    def setUp(self):
        self.work = Path(self.enterContext(tempfile.TemporaryDirectory())).resolve()
        self.remote = self.work / "origin"
        self.remote.mkdir()
        self.git("init", "--quiet", "--object-format=sha1")
        self.git("config", "user.name", "Fixture")
        self.git("config", "user.email", "fixture@example.invalid")
        self.first = self.commit("first")
        self.second = self.commit("second")
        self.destination = self.work / "checkout"

    def git(self, *args):
        return subprocess.check_output(["git", *args], cwd=self.remote, text=True).strip()

    def commit(self, text):
        (self.remote / "marker").write_text(text)
        self.git("add", "marker")
        self.git("commit", "--quiet", "-m", text)
        return self.git("rev-parse", "HEAD")

    def checkout(self, revision):
        sources._first_checkout(self.destination, {"rev": revision, "url": self.remote.as_uri()})

    def test_two_first_checkouts_accept_the_same_clean_winner(self):
        simultaneous = Barrier(2)
        original = Path.rename

        def promote(path, target):
            if target == self.destination:
                simultaneous.wait(timeout=10)
            return original(path, target)

        with patch.object(Path, "rename", promote), ThreadPoolExecutor(max_workers=2) as pool:
            pending = [pool.submit(self.checkout, self.second) for _ in range(2)]
            for task in pending:
                task.result(timeout=15)
        sources.check_pin(self.destination, self.second)
        self.assertEqual((self.destination / "marker").read_text(), "second")

    def test_different_pin_does_not_replace_winner(self):
        self.checkout(self.first)
        with self.assertRaisesRegex(SystemExit, "Managed fixture source changed"):
            self.checkout(self.second)
        sources.check_pin(self.destination, self.first)

    def test_dirty_winner_does_not_get_reset(self):
        self.checkout(self.second)
        (self.destination / "marker").write_text("dirty")
        with self.assertRaisesRegex(SystemExit, "Managed fixture source changed"):
            self.checkout(self.second)
        self.assertEqual((self.destination / "marker").read_text(), "dirty")


if __name__ == "__main__":
    unittest.main()
