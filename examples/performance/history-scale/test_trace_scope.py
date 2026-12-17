import unittest

from trace_scope import SCOPES, spans


def marker(action, t, scope=1, name=SCOPES[0], wall_offset=0):
    return dict(event=action, phase=name, scope_id=scope, elapsed_us=t, wall_time_ns=t*1000+wall_offset)


def scan(seq, t, length, pss, wall_offset=0):
    return dict(sequence=seq, mono_ns=t*1000, wall_ns=t*1000+wall_offset, duration_ns=length*1000,
                pss_kib=pss, core_kib=pss//2, modules_kib=pss-pss//2)


class ScopeScanTests(unittest.TestCase):
    def test_complete_scans_only_with_larger_crossing_peaks_excluded(self):
        markers = [marker("begin",100), marker("end",200)]
        scans = [scan(1,80,22,999), scan(2,102,4,80), scan(3,125,6,150),
                 scan(4,180,30,2000), scan(5,220,2,4000)]
        r=spans(markers,scans)
        self.assertEqual(r["clock_guard_ns"],1000)
        scope,=r["scopes"]
        self.assertEqual((scope["contained"],scope["boundary"],scope["peak"]["sequence"]), (2,2,3))
        self.assertEqual(scope["peak"]["core_kib"]+scope["peak"]["modules_kib"],150)

    def test_absent_legacy_marks_and_unresolved_clock_jitter_do_not_imply_zero(self):
        events=[marker("begin",100),marker("end",105),marker("point",140,wall_offset=25000)]
        out=spans(events,[scan(0,101,2,99)])
        self.assertEqual(out["clock_guard_ns"],26000)
        self.assertEqual(out["scopes"][0]["contained"],0)
        self.assertIsNone(out["scopes"][0]["peak"])
        self.assertIn("startup.display.background_publish",out["absent"])
        self.assertEqual(spans([marker("point",1)], [scan(0,1,2,10)])["absent"],list(SCOPES))

    def test_scope_ids_not_order_prevent_associating_unrelated_end(self):
        events=[marker("begin",100),marker("end",110,scope=2)]
        for markers in (events,events[:1],events[1:],[marker("begin",100),marker("end",90)],
                        [marker("begin",100),marker("end",110),marker("end",120)]):
            with self.subTest(markers=markers),self.assertRaises(ValueError):
                spans(markers,[scan(0,0,1,1)])

    def test_peak_window_uses_the_same_scan_and_only_its_scope(self):
        marks = [marker("begin", 100), marker("sample", 150, name="rendered"),
                 marker("sample", 160, scope=2, name="other"),
                 marker("sample", 190, name="prefix"), marker("end", 220)]
        inside = scan(3, 155, 20, 101)
        crossing = scan(1, 145, 10, 151)
        def peak(events, *rows):
            return spans(events, rows)["scopes"][0]["peak"]
        self.assertEqual(peak(marks, inside)["window"], dict(after="rendered", before="prefix"))
        # Never silently choose a smaller sample to obtain a named interval.
        result = peak(marks, crossing, inside)
        self.assertEqual(result["sequence"], 1)
        self.assertIsNone(result["window"])
        self.assertIsNone(peak(marks, scan(1, 151, 39, 10))["window"])  # clock guard
        self.assertIsNone(peak([marks[0], marks[-1]], inside)["window"])
        self.assertIsNone(peak(marks + [marks[1]], inside)["window"])
        self.assertIsNone(peak(marks, scan(4, 210, 20, 150)))

    def test_first_equal_peak_wins_and_guarded_border_is_inclusive(self):
        marks = [marker("begin", 100), marker("end", 200)]
        rows = [scan(91, 120, 5, 500), scan(4, 194, 5, 500),
                scan(15, 194, 6, 900), scan(5, 150, 1, 500)]
        scope, = spans(marks, rows)["scopes"]
        self.assertEqual((scope["contained"], scope["boundary"]), (3, 1))
        self.assertEqual(scope["peak"]["sequence"], 91)
        scope, = spans(marks, rows[1:])["scopes"]
        self.assertEqual(scope["peak"]["sequence"], 4)

    def test_late_ambiguous_mark_never_names_an_earlier_window(self):
        marks = [marker("begin", 100), marker("sample", 120, name="early"),
                 marker("sample", 180, name="late"), marker("end", 220)]
        rows = [scan(4, 130, 5, 500)]
        scope, = spans(marks, rows)["scopes"]
        self.assertEqual(scope["peak"]["window"], dict(after="early", before="late"))
        scope, = spans(marks + [marker("sample", 180, name="duplicate")], rows)["scopes"]
        self.assertIsNone(scope["peak"]["window"])

    def test_single_pass_keeps_the_original_stream_and_only_cold_scan_metadata(self):
        from trace_scope import capture_cold_scans
        row = dict(type="sample", phase="first_resident_idle", sequence=3, wall_time_ns=10000,
                   monotonic_ns=9000, scan_duration_seconds=1e-6, memory_unobserved_owned=[],
                   subject=dict(pss_kib=5, memory_incomplete_pids=[]),
                   groups=dict(backend=dict(pss_kib=2), modules=dict(pss_kib=3)))
        rows = [dict(type="phase"), row, dict(row, phase="restart_launch")]
        scans = []
        self.assertEqual(list(capture_cold_scans(iter(rows), scans)), rows)
        self.assertEqual(scans, [dict(sequence=3, wall_ns=10000, mono_ns=9000, duration_ns=1000,
                                      pss_kib=5, core_kib=2, modules_kib=3)])
        for invalid in (dict(row, memory_unobserved_owned=[1]), dict(row, wall_time_ns=None),
                        dict(row, scan_duration_seconds=-1), dict(row, groups=dict(
                            backend=dict(pss_kib=2), modules=dict(pss_kib=4)))):
            with self.assertRaises(ValueError):
                list(capture_cold_scans([invalid], []))
