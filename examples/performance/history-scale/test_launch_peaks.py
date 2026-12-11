import copy
import unittest

from launch_peaks import PHASES, attribute


class LaunchPeaksTest(unittest.TestCase):
    bins = {k: dict(path=f"/test/{k}") for k in ("module", "binary", "storage")}

    def setUp(self):
        self.rows = []
        for phase in PHASES:
            for seq, (core, store, ref) in enumerate(((1, 100, 2), (60, 80, 1), (100, 1, 4))):
                values = [("backend", "binary", core), ("modules", "storage", store),
                          ("modules", "module", ref), ("controller", "observer", 8000)]
                self.rows.append(dict(sequence=seq, type="sample", phase=phase,
                    root_pid=42, root_start_ticks=123, memory_unobserved_owned=[],
                    subject=dict(pss_kib=core + store + ref, process_count=3, memory_incomplete_pids=[]),
                    processes=[dict(group=g, exe=f"/test/{exe}", Pss=pss) for g, exe, pss in values]))
        self.expected = {phase: dict(samples=3, pss_kib=dict(peak=141)) for phase in PHASES}

    def test_individual_peaks_keep_all_roles_in_same_sample(self):
        results = attribute(self.rows, self.expected, self.bins)
        for phase in PHASES:
            peaks = results[phase]["peaks"]
            self.assertEqual(peaks["subject"], dict(sequence=1, subject=141, core=60, storage=80, reference=1))
            self.assertEqual((peaks["core"]["sequence"], peaks["storage"]["sequence"]), (2, 0))

    def test_refuses_missing_or_misattributed_evidence(self):
        for which in ("path", "count", "unobserved", "missing scan", "incomplete", "wrong saved peak"):
            rows, phases = copy.deepcopy(self.rows), copy.deepcopy(self.expected)
            if which == "path":
                rows[0]["processes"][0]["exe"] = "/different/binary"
            elif which == "count":
                rows[0]["subject"]["process_count"] = 1
            elif which == "unobserved":
                rows[0]["memory_unobserved_owned"] = [dict(pid=43, start_ticks=80)]
            elif which == "missing scan":
                rows.pop(0)
            elif which == "incomplete":
                rows[0]["subject"]["memory_incomplete_pids"] = [43]
            else:
                phases[PHASES[0]]["pss_kib"]["peak"] += 1
            with self.subTest(which=which), self.assertRaises(ValueError):
                attribute(rows, phases, self.bins)
