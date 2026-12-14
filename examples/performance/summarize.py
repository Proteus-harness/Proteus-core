#!/usr/bin/env python3
"""Compare existing performance reports; no builds or measured processes are started."""
import argparse
from collections import Counter, defaultdict
import json
import math
from pathlib import Path
import statistics
from urllib.parse import quote

from common.proc_sampler import PHASE_INTERVAL_POLICY, PhaseIntervals

SIDES = {'before': 'до', 'after': 'после'}


def get(value, *keys):
    for key in keys:
        value = value.get(key) if isinstance(value, dict) else None
    return value


def number(value):
    return isinstance(value, (int, float)) and not isinstance(value, bool) and math.isfinite(value)


def cell(values, divisor=1):
    values = [value / divisor for value in values if number(value)]
    if not values:
        return 'н/д'
    result = f'{statistics.median(values):.2f}'
    if len(values) > 1:
        result += f' [{min(values):.2f}–{max(values):.2f}]'
    return result


def escape(value):
    return str(value).replace('|', '\\|').replace('\n', ' ')


def source_link(path):
    # These are filesystem paths, not URLs with queries or fragments.
    label = escape(str(path).replace('\\', '\\\\')).replace('[', '\\[').replace(']', '\\]')
    target = quote(path.as_posix(), safe='/:')
    return f'[{label}](<{target}>)'


def table(headers, rows):
    return ['| ' + ' | '.join(map(escape, headers)) + ' |',
            '| ' + ' | '.join('---' for _ in headers) + ' |'] + [
                '| ' + ' | '.join(map(escape, row)) + ' |' for row in rows] + ['']


def comparison_table(title, names, select, columns):
    def rows():
        for name in names:
            for side, version in SIDES.items():
                runs = select(name, side)
                yield [name, version, len(runs)] + [
                    cell((run.get(key) for run in runs), divisor) for key, divisor in columns.values()]
    return table([title, 'Версия', 'n', *columns], rows())


def profile(report):
    command = report.get('command', [])
    return command[command.index('--profile') + 1] if '--profile' in command else report.get('profile')


def read_samples(path):
    with path.open() as stream:
        for line in stream:
            yield json.loads(line)


def observe_settled_peak(peaks, item):
    phase = item.get('phase', '')
    if item.get('type') != 'sample' or not (phase == 'teardown' or
            (phase.startswith('round_settled_') and phase[len('round_settled_'):].isdigit())):
        return
    groups = item.get('groups', {})
    if (item.get('memory_incomplete_pids') != [] or not number(item.get('pss_kib'))
            or not groups or not all(number(v.get('pss_kib')) for v in groups.values())
            or sum(v['pss_kib'] for v in groups.values()) != item['pss_kib']):
        peaks[phase] = None  # A partial scan can conceal the largest peak.
        return
    if phase not in peaks or (peaks[phase] is not None and item['pss_kib'] > peaks[phase]['pss_kib']):
        peaks[phase] = {key: item.get(key) for key in
                        ('sequence', 'pss_kib', 'private_kib', 'pss_anon_kib', 'pss_file_kib',
                         'pss_shmem_kib', 'swap_pss_kib')}
        peaks[phase]['groups'] = {name: group['pss_kib'] for name, group in groups.items()
                                  if group['pss_kib'] or group.get('process_count')}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    inputs = [(kind, side) for kind in ('native', 'idle', 'active', 'build') for side in SIDES]
    for kind, side in inputs:
        parser.add_argument(f'--{kind}-{side}', type=Path,
                            action='append' if kind in ('idle', 'active') else 'store')
    parser.add_argument('--output', type=Path, required=True)
    args = parser.parse_args()
    if args.output.exists():
        parser.error(f'output already exists: {args.output}')
    memory, readiness, builds = defaultdict(lambda: defaultdict(list)), defaultdict(lambda: defaultdict(list)), {}
    failed, notices, settled = [], [], []
    loaded = {}
    for kind, side in inputs:
        paths = getattr(args, f'{kind}_{side}') or []
        if isinstance(paths, Path):
            paths = [paths]
        for path in dict.fromkeys(path.resolve() for path in paths):
            loaded[kind, side, path] = json.loads(path.read_text())
    if not loaded:
        parser.error('provide at least one input report')
    build_profiles = {profile(report) for (kind, _, _), report in loaded.items() if kind == 'build'}
    if len(build_profiles) > 1:
        parser.error(f'build profiles differ: {build_profiles}; compare fast/release separately')
    idle_sources = Counter(side for kind, side, _ in loaded if kind == 'idle')
    for (kind, side, path), report in loaded.items():
        label = SIDES[side]
        if report.get('status') == 'running':
            notices.append(f'{path}: прогон ещё выполняется; учтены только завершённые успешные кейсы.')
        if kind == 'build':
            if report.get('status') != 'complete':
                failed.append(f'Сборка {label}, {path}: {report.get("error", report.get("status", "нет status"))}')
            else:
                builds[side] = report
            continue
        rows = report.get('results' if kind == 'native' else 'runs', [report])
        if not rows:
            notices.append(f'{path}: завершённых кейсов нет.')
        legacy_trace_label = 'режим трассировки не указан'
        if kind in ('idle', 'active') and any('instrumentation' not in row for row in rows):
            manifest_path = path.parent / 'invocation.json'
            if manifest_path.is_file() and report.get('binaries'):
                manifest = json.loads(manifest_path.read_text())
                if manifest.get('binaries') == report['binaries']:
                    requested = get(manifest, 'arguments', 'memory_trace')
                    if requested is False:
                        legacy_trace_label = 'без трассировки'
                    elif requested is True:
                        legacy_trace_label = 'трассировка запрошена, квитанции нет'
        for row in rows:
            messages = row.get('messages' if kind == 'native' else 'messages_per_session', 'н/д')
            peers = 1 if kind == 'native' else row.get('peers', 'н/д')
            scope = {'native': 'GUI', 'idle': 'HTTP backends', 'active': 'AgentControl'}[kind]
            scenario = f'{scope}: {messages} сообщений × {peers} сессий'
            model_rows = row.get('model_history_rows', report.get('model_history_rows'))
            if kind == 'idle':
                # The display count does not identify the retained model history.
                # A compacted journal may even retain all its input rows.
                mode = row.get('history_mode', report.get('history_mode')) or 'н/д'
                count = model_rows if model_rows is not None else (messages if mode == 'full' else 'н/д')
                scenario += f': model history {count} ({mode})'
                # Equal row counts need not imply equal journals. Even zero-payload
                # requests repeat the active history; don't group by total bytes.
                text = row.get('text_repeats', 'н/д')
                requests = row.get('seed_model_requests', 'н/д')
                extra = row.get('request_payload_kib', 'н/д')
                scenario += f': текст ×{text}, запросов {requests}, добавка {extra} КиБ/запрос'
                if idle_sources[side] > 1 and 'н/д' in (text, requests, extra):
                    scenario += f': отдельный отчёт {path}'
            if kind == 'active' or (kind == 'native' and model_rows is not None):
                scenario += f': model history {model_rows if model_rows is not None else messages}'
            if kind in ("idle", "active"):
                labels = {"untraced": "без трассировки", "memory-trace": "диагностическая трассировка"}
                scenario += ": " + labels.get(row.get("instrumentation"), legacy_trace_label)
            measurement = row if kind == 'native' else row.get('measurement', {})
            wrong_mode = kind != 'native' and row.get('mode', report.get('mode')) != (
                'resume-idle' if kind == 'idle' else 'agent-control')
            if row.get('status') != 'passed' or measurement.get('status') == 'failed' or wrong_mode:
                reason = ('режим отчёта не соответствует аргументу CLI' if wrong_mode else
                          row.get('error') or measurement.get('error') or row.get('status', 'нет status'))
                failed.append(f'{scenario}, {label}, repeat={row.get("repeat", "н/д")}, {path}: {reason}')
                continue
            if kind == 'native':
                scenario += ': ' + row.get('cache', 'н/д')
                peak = row.get('measured_peak_kib') or get(row, 'counters', 'sampled_simultaneous_peaks_kib') or {}
                memory[scenario][side].append(dict(**row.get('median', {}), peak_rss=peak.get('rss_kib'),
                    peak_pss_swap=peak.get('pss_swap_kib'), cpu=row.get('idle_cpu_percent_one_core')))
                for stage in ('backend.ready', 'window.create', 'chat.snapshot.applied', 'chat.transcript.render'):
                    readiness[(scenario, stage + ', мс')][side].append(get(row, 'stages', stage, 'elapsed_ms'))
                external = row.get('external_readiness_observed_s')
                readiness[(scenario, 'внешнее наблюдение готовности, мс')][side].append(external * 1000 if number(external) else None)
            else:
                phases = measurement.get('phases', {})
                if phases and measurement.get('phase_interval_policy') != PHASE_INTERVAL_POLICY:
                    notices.append(f'{path}: сохранённые subject phase CPU aggregates не подтверждают whole-interval policy; '
                                   'они показаны как записаны, без ретроактивного пересчёта.')
                memory[scenario + ': пик всего кейса'][side].append(dict(
                    peak_rss=measurement.get('sampled_peak_rss_kib'),
                    peak_pss_swap=measurement.get('sampled_peak_pss_swap_kib')))
                wanted = ('first_resident_idle', 'restart_resident_idle') if kind == 'idle' else tuple(
                    phase for phase in phases if phase not in ('launch', 'teardown'))
                for phase in wanted:
                    data = phases.get(phase, {})
                    if not data:
                        continue
                    values = {key: get(data, key, 'median') for key in ('rss_kib', 'pss_kib', 'swap_pss_kib', 'pss_swap_kib')}
                    values.update(peak_rss=get(data, 'rss_kib', 'peak'), peak_pss_swap=get(data, 'pss_swap_kib', 'peak'),
                                  cpu=data.get('cpu_percent_one_core_weighted_mean'))
                    memory[scenario + ': ' + phase][side].append(values)
                    if data.get('excluded_interval_seconds', 0) > 0:
                        notices.append(f'{path}, {phase}: из phase CPU/IO исключено '
                                       f'{data["excluded_interval_seconds"]:.6g} с смешанных/неподтверждённых интервалов; '
                                       f'учтено {data.get("observed_interval_seconds", 0):.6g} с.')
                if kind == 'idle':
                    for cache in ('first', 'restart'):
                        for key in ('all_http_bound_ms', 'all_snapshots_ready_ms'):
                            readiness[(scenario + ': ' + cache, key + ', мс')][side].append(get(measurement, 'readiness', cache, key))
                else:
                    events = measurement.get('events', [])
                    samples_path = Path(row.get('path', path.parent)) / 'samples.jsonl'
                    if samples_path.is_file():
                        phase_intervals = PhaseIntervals()
                        memory_keys = ('rss_kib', 'pss_kib', 'swap_pss_kib', 'pss_swap_kib')
                        sample_keys = memory_keys + ('interval_cpu_percent_one_core', 'interval_seconds')
                        samples = []
                        peaks = {}
                        for item in read_samples(samples_path):
                            observe_settled_peak(peaks, item)
                            eligible = phase_intervals.observe(item)
                            if item.get('type') == 'sample' and item.get('phase') == 'resident_idle':
                                sample = {key: item[key] for key in sample_keys if key in item}
                                sample['full_tree_complete'] = (item.get('memory_incomplete_pids') == []
                                                                and item.get('memory_unobserved_owned', []) == [])
                                sample['phase_interval_eligible'] = eligible
                                samples.append(sample)
                        expected = [f"round_settled_{event['data']['round']}" for event in events
                                    if event.get('phase') == 'round_settled' and 'round' in event.get('data', {})]
                        if any(event.get('phase') == 'teardown' for event in events):
                            expected.append('teardown')
                        for phase in dict.fromkeys([*expected, *peaks]):
                            peak = peaks.get(phase)
                            if peak is None:
                                notices.append(f'{samples_path}, {phase}: нет полной серии выборок памяти дерева.')
                                continue
                            groups = ', '.join(f'{name}: {size / 1024:.2f}' for name, size in peak['groups'].items())
                            settled.append([scenario, label, row.get('repeat', 'н/д'), phase, peak['sequence'],
                                            *[cell([peak[key]], 1024) for key in (
                                                'pss_kib', 'private_kib', 'pss_anon_kib', 'pss_file_kib',
                                                'pss_shmem_kib', 'swap_pss_kib')], groups])
                        incomplete = sum(not sample['full_tree_complete'] for sample in samples)
                        if incomplete:
                            notices.append(f'{samples_path}: неполное покрытие памяти полного дерева в resident_idle '
                                           f'({incomplete}/{len(samples)} выборок); сводка с управляющим процессом '
                                           'для этого повтора не показана. Оценка backend и модулей независима.')
                        elif samples:
                            values = {key: statistics.median(item[key] for item in samples)
                                      for key in memory_keys}
                            intervals = [item for item in samples if item['phase_interval_eligible']]
                            values.update(peak_rss=max(item['rss_kib'] for item in samples),
                                          peak_pss_swap=max(item['pss_swap_kib'] for item in samples),
                                          cpu=sum((item.get('interval_cpu_percent_one_core') or 0)*item['interval_seconds'] for item in intervals)
                                          / sum(item['interval_seconds'] for item in intervals) if intervals else None)
                            memory[scenario+': resident_idle + управляющий процесс'][side].append(values)
                            if len(intervals) != len(samples):
                                notices.append(f'{samples_path}: full-tree idle CPU использует '
                                               f'{len(intervals)}/{len(samples)} сэмплов с подтверждённым целым интервалом; '
                                               'границы и legacy samples без interval-start provenance исключены, память сохранена.')
                    elif events:
                        notices.append(f'{samples_path}: сырые выборки не найдены, пик дерева после хода не показан.')
                    for phase in ('parent_ready', 'all_models_entered', 'round_settled'):
                        elapsed = [event.get('elapsed_ms') for event in events if event.get('phase') == phase]
                        readiness[(scenario, phase + ' (первое событие), мс')][side].append(elapsed[0] if elapsed else None)
                    readiness[(scenario, 'максимум параллельных model calls')][side].append(get(measurement, 'model_overlap', 'maximum_in_flight'))
    lines = ['# Сравнение производительности Proteus', '',
             'В ячейках: медиана независимых повторов [минимум–максимум]; n — число успешных кейсов. '
             'Память — MiB (KiB / 1024). Отсутствующие значения: н/д. Проваленные кейсы исключены.', '',
             'GUI включает native, backend и дочерние modules/extensions. HTTP backends — независимые процессы Core '
             'и modules без GUI; это сценарий resume-idle. AgentControl — настоящие spawn/wait/resume с fake model '
             'и read_file; Python/driver overhead исключён из измеряемой памяти. Число сообщений задано в каждой сессии.', '',
             'Дополнительные строки «+ управляющий процесс» включают Rust AgentControl driver и всё его дерево; внешний Python измеритель в них не входит.', '',
             'CPU — среднее с весом по времени внутри фазы (100% = одно ядро), затем медиана повторов. '
             'Новая history-scale policy учитывает лишь интервалы целиком после наблюдавшегося phase marker; '
             'coverage и исключения приведены отдельно. Сохранённые legacy aggregates не переоцениваются. '
             'RSS суммирует разделяемые страницы; PSS распределяет их. PSS+SwapPss учитывает вытеснение в swap. '
             'Пики — максимумы одновременных сэмплов внутри каждого кейса/фазы, затем медиана повторов; '
             'короткие пики между сэмплами могут быть пропущены. OS cache не сбрасывается; first — пустой кэш приложения, restart — повторный процесс.', '']
    if notices:
        lines += ['## Ограничения и неполные данные', ''] + [f'- {escape(item)}' for item in notices] + ['']
    lines += ['## Память и CPU', '']
    lines += comparison_table('Сценарий', sorted(memory), lambda name, side: memory[name].get(side, ()), {
        'RSS MiB': ('rss_kib', 1024), 'PSS MiB': ('pss_kib', 1024), 'SwapPss MiB': ('swap_pss_kib', 1024),
        'PSS+Swap MiB': ('pss_swap_kib', 1024), 'Пик RSS MiB': ('peak_rss', 1024),
        'Пик PSS+Swap MiB': ('peak_pss_swap', 1024), 'CPU %': ('cpu', 1),
    })
    if settled:
        lines += ['## Дерево AgentControl после хода', '',
                  'Каждая строка — один повтор и одна выборка на наибольшем PSS дерева '
                  'в наблюдаемой фазе после round_settled либо после drop владельца (teardown). '
                  'Включён driver и все его потомки, не GUI. Фазы привязаны к моменту получения события. '
                  'Это не пик внутри записи хода и не доказательство освобождения всех процессов. '
                  'PSS по группам относится к той же выборке; private и составляющие PSS не складываются.', '']
        lines += table(['Сценарий', 'Версия', 'Повтор', 'Фаза', 'Выборка', 'Пик PSS MiB', 'Private MiB',
                        'PSS anon MiB', 'PSS file MiB', 'PSS shmem MiB', 'SwapPss MiB', 'PSS групп, MiB'], settled)
    lines += ['## Готовность', '', 'Внутренние GUI milestones отсчитываются от запуска native. '
              'window.create подтверждает создание окна; chat.transcript.render — выполнение рендера истории. '
              'Внешнее наблюдение включает задержку polling. HTTP ready означает доступность всех запущенных peers.', '']
    lines += table(['Сценарий', 'Показатель', 'До', 'После'], [
        [scenario, metric, cell(sides.get('before', [])), cell(sides.get('after', []))]
        for (scenario, metric), sides in sorted(readiness.items())])
    if builds:
        lines += ['## Сборка', '', f'Профиль: {next(iter(build_profiles)) or "н/д"}. '
                  'warmup и restore представлены отдельно от стоимости edit; target сохраняется. '
                  'rebuilt_artifacts — число Cargo targets, не число уникальных packages.', '']

        def build_runs(phase, side):
            return [row for row in builds.get(side, {}).get('phases', []) if row.get('exit_code') == 0
                    and (row.get('phase') == phase or row.get('phase', '').endswith('-' + phase))]

        lines += comparison_table('Фаза', ('warmup', 'noop', 'edit', 'restore'), build_runs, {
            'Wall с': ('wall_seconds', 1), 'User с': ('user_seconds', 1),
            'System с': ('system_seconds', 1), 'Rebuilt artifacts': ('rebuilt_artifacts', 1),
        })
    lines += ['## Исключённые кейсы', ''] + ([f'- {escape(item)}' for item in failed] if failed else ['Нет в переданных отчётах.']) + ['']
    lines += ['## Исходные отчёты', ''] + [f'- {kind}, {side}: {source_link(path)}' for kind, side, path in loaded]
    args.output.parent.mkdir(parents=True, exist_ok=True)
    with args.output.open('x') as stream:
        stream.write('\n'.join(lines) + '\n')
    print(args.output)


if __name__ == '__main__':
    main()
