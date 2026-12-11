"""Read one completed history-scale case. Do not start a process or load a session."""
import argparse
import json
from pathlib import Path


AGES = (5, 15, 30)
PHASES = {'agent-control': ('resident_idle',),
          'resume-idle': ('first_resident_idle', 'restart_resident_idle')}
MEMORY = ('pss_kib', 'private_kib', 'pss_anon_kib', 'pss_file_kib', 'pss_shmem_kib', 'swap_pss_kib')
SECOND = 1_000_000_000


def observation(row, age):
    point = {'observed_age_s': age / SECOND, 'sequence': row['sequence'],
             'scan_duration_s': row.get('scan_duration_seconds')}
    if row.get('memory_incomplete_pids') != []:
        return dict(point, status='incomplete')
    groups = row.get('groups', {})
    if (not groups or any(type(group.get('pss_kib')) is not int for group in groups.values())
            or sum(group['pss_kib'] for group in groups.values()) != row.get('pss_kib')):
        return dict(point, status='inconsistent_groups')
    return dict(point, status='observed', **{field: row.get(field) for field in MEMORY},
                groups={name: {'pss_kib': group['pss_kib'], 'process_count': group['process_count']}
                        for name, group in groups.items()})


def timeline(rows, mode):
    phases = {name: {age: {'status': 'no_marker'} for age in AGES} for name in PHASES[mode]}
    seen = set()
    phase = None
    for row in rows:
        if row.get('type') == 'phase':
            phase = row.get('phase')
            if phase in phases:
                if phase in seen:
                    raise ValueError(f'duplicate idle phase marker: {phase}')
                started = row['monotonic_ns']
                if type(started) is not int:
                    raise ValueError(f'invalid idle phase clock: {phase}')
                seen.add(phase)
                phases[phase] = {age: {'status': 'not_reached'} for age in AGES}
        if row.get('type') != 'sample' or phase not in phases or row.get('phase') != phase:
            continue
        elapsed = row['monotonic_ns'] - started
        for age in AGES:
            lag = elapsed - age * SECOND
            if lag >= 0 and phases[phase][age]['status'] == 'not_reached':
                phases[phase][age] = (observation(row, elapsed) if lag <= SECOND else
                                      {'status': 'sampling_gap', 'observed_age_s': elapsed / SECOND})
    return phases


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('case', type=Path, help='history-scale messages-…-peers-…-repeat-… directory')
    args = parser.parse_args()
    try:
        report = json.loads((args.case/'report.json').read_text())
        if report.get('status') != 'passed' or report.get('mode') not in PHASES:
            raise ValueError('a passed standalone history-scale case is required')
        with (args.case/'samples.jsonl').open() as stream:
            phases = timeline((json.loads(line) for line in stream), report['mode'])
    except (ValueError, OSError, TypeError, KeyError) as error:
        parser.error(str(error))
    print(json.dumps({key: report.get(key) for key in
                      ('mode', 'messages_per_session', 'model_history_rows', 'peers', 'repeat')} |
                     {'idle_age_seconds': phases}, indent=2, allow_nan=False))


if __name__ == '__main__':
    main()
