"""Linux process-tree observations, including descendants reparented during teardown."""
import os
from pathlib import Path
import sys

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "common"))
from proc_sampler import matching_pids, table as process_table, tree_pids

PROC = Path('/proc')


def table():
    # The peer benchmark aborts on a truncated stat instead of skipping the PID.
    return process_table(PROC, reject_short=True)


class Tree:
    def __init__(self, root):
        self.root = root
        self.root_start = table().get(root, {}).get("start_ticks")
        self.owned = {}
        self.last = {}

    def sample(self):
        current = table()
        seeds = matching_pids(current, self.owned)
        if self.root_start is not None and current.get(self.root, {}).get("start_ticks") == self.root_start:
            seeds.append(self.root)
        rows = []
        for pid in sorted(tree_pids(current, seeds)):
            row = {key: current[pid][key] for key in (
                "parent", "name", "start_ticks", "cpu_ticks", "minor_faults", "major_faults", "pid"
            )}
            self.owned[pid] = row['start_ticks']
            path = PROC / str(pid)
            try:
                for line in (path / 'smaps_rollup').read_text().splitlines():
                    key, _, value = line.partition(':')
                    if key in ('Rss', 'Pss', 'SwapPss', 'Private_Clean', 'Private_Dirty'):
                        row[key] = int(value.split()[0])
                for line in (path / 'io').read_text().splitlines():
                    key, _, value = line.partition(':')
                    row[key] = int(value)
                for line in (path / 'status').read_text(encoding='utf-8', errors='replace').splitlines():
                    key, _, value = line.partition(':')
                    if key in ('VmHWM', 'Threads'):
                        row[key] = int(value.split()[0])
            except (OSError, ValueError):
                continue
            self.last[(pid, row['start_ticks'])] = row
            rows.append(row)
        return dict(processes=rows,
                    pss_swap_kib=sum(p.get('Pss', 0)+p.get('SwapPss', 0) for p in rows),
                    rss_kib=sum(p.get('Rss', 0) for p in rows))

    def totals(self):
        fields = ('cpu_ticks', 'wchar', 'write_bytes', 'syscw', 'rchar', 'read_bytes',
                  'syscr', 'minor_faults', 'major_faults')
        totals = {field: sum(row.get(field, 0) for row in self.last.values()) for field in fields}
        totals['cpu_seconds'] = totals['cpu_ticks'] / os.sysconf('SC_CLK_TCK')
        totals['observed_processes'] = len(self.last)
        return totals
