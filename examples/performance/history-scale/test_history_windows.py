"""Opt-in history-window comparison, no runtime or persistent data."""
import unittest
from urllib.parse import parse_qs, urlsplit

from sse_detach_probe import compare_history_pages


class WindowComparisonTests(unittest.TestCase):
    def compare(self, total, change=None):
        rows = [dict(message_id=str(i), text=f"Строка {i}", streaming=False) for i in range(total)]
        entry = dict(rows=total, ids=[r["message_id"] for r in rows], session_dir="/a & b")
        revision = "r+/#&1"
        current = dict(revision=revision, total=total, start=max(0, total - 50), messages=rows[-50:])
        calls = []

        def rpc(method, path):
            url = urlsplit(path)
            self.assertEqual((method, url.path), ("GET", "/history/page"))
            params = parse_qs(url.query, strict_parsing=True)
            before, limit = int(params["before"][0]), int(params["limit"][0])
            self.assertEqual(params, dict(session_dir=[entry["session_dir"]], revision=[revision],
                                          before=[str(before)], limit=[str(limit)]))
            calls.append((before, limit))
            start = max(0, before - limit)
            page = dict(start=start, revision=revision, total=total,
                        messages=[row.copy() for row in rows[start:before]])
            if change:
                return change(before, limit, page)
            return 200, page

        report = compare_history_pages(rpc, entry, current)
        self.assertEqual(sum(w["calls_50"] + w["calls_100"] for w in report["windows"]), len(calls))
        return report, calls

    def test_full_partial_and_empty_comparisons(self):
        for total in (100, 120):
            report, calls = self.compare(total)
            self.assertEqual(report["default_rows"], 50)
            self.assertEqual([w["returned"] for w in report["windows"]], [100, total - 50, 0])
            self.assertEqual(calls, [(total, 100), (total, 50), (total - 50, 50),
                                    (total - 50, 100), (total - 50, 50)]
                             + ([(20, 50)] if total == 120 else []) + [(0, 100), (0, 50)])

    def test_refuse_wrong_windows_even_when_count_matches(self):
        for change in (lambda p: (400, {}),
                       lambda p: (200, dict(p, revision="stale")),
                       lambda p: (200, dict(p, total=121)),
                       lambda p: (200, dict(p, start=1)),
                       lambda p: (200, dict(p, messages=p["messages"][:-1])),
                       lambda p: (200, dict(p, messages=[dict(m, streaming=0) for m in p["messages"]])),
                       lambda p: (200, dict(p, messages=[dict(m, text="bad") for m in p["messages"]]))):
            with self.assertRaises(ValueError):
                self.compare(120, lambda b, n, p: change(p) if (b, n) == (20, 50) else (200, p))
        # All queries agree on a wrong ID outside the default page.
        def wrong_id(before, limit, page):
            for row in page["messages"]:
                if row["message_id"] == "52":
                    row["message_id"] = "51"
            return 200, page
        with self.assertRaisesRegex(ValueError, "journal"):
            self.compare(120, wrong_id)
