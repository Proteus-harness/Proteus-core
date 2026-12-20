#!/usr/bin/env python3
"""Check real Responses prefixes through OCM edits, restore and a cold restart.

Uses the Forge history fixtures. The result is a common *item* prefix, not a
provider cache receipt. No model traffic leaves the loopback interface.
"""
import argparse
import json
import os
import queue
import tempfile
import threading
from concurrent.futures import ThreadPoolExecutor
from http.server import ThreadingHTTPServer
from pathlib import Path

import history_bench as bench
from history_bench_seed import MIB, encoded, require, seed

# The last result is not yet selectable. Edit only already published groups.
# Tuples name excluded *tool* groups after excluding the seeded archive.
EDITS = {4: ((2,), 'note-one'), 6: ((2,), 'note-two'), 8: ((2, 5), 'note-two'),
         10: ((0, 2, 5), 'note-two'), 12: ((2, 5), 'note-two'), 14: ((), '')}
STEPS = 17


def edit(folder, seed_ids, step):
    groups, notes = EDITS[step]
    path = folder / 'work/memory.json'
    current = json.loads(path.read_bytes())
    ids = [json.loads(line)['id'] for line in (folder / 'index.jsonl').read_text().splitlines() if line]
    require(ids[:len(seed_ids)] == seed_ids, 'archive changed before edit')
    current.update(notes=notes, exclude=seed_ids + [ids[len(seed_ids) + g] for g in groups])
    stage = path.with_suffix('.tmp')
    stage.write_bytes(encoded(current))
    stage.replace(path)


def wire(value):
    # The seed encoder sorts keys for digest checks. Keep adapter field order here.
    return json.dumps(value, ensure_ascii=False, separators=(',', ':')).encode()


def shared(old, new):
    return next((i for i, (a, b) in enumerate(zip(old, new)) if a != b), min(len(old), len(new)))


def verify(data, session_id, step, hidden, notes):
    req = json.loads(data)
    require(req.pop('prompt_cache_key', None) == f'proteus:session:{session_id}', 'unstable cache route')
    require(req['client_metadata']['session_id'] == session_id, 'wrong request session')
    items = req.pop('input')
    require(bench.HIDDEN.encode() not in data and items[1]['content'][0]['text'] == bench.ANCHOR
            and items[2]['content'][0]['text'] == bench.PROMPT, 'lost anchor or archive leak')
    tools = [item for item in items if item.get('type') in ('function_call', 'function_call_output')]
    wanted = []
    for i in range(step):
        if i not in hidden:
            call = bench.next_call(i)
            wanted.extend([call, dict(type='function_call_output', call_id=call['call_id'], output=bench.RESULT)])
    require(tools == wanted, 'missing, reordered, stale or partial tool pair')
    for value in ('note-one', 'note-two'):
        require(data.count(value.encode()) == int(value == notes), 'stale or missing note')
    return items, req


def run(root, folder, *, with_usage=False, previous=None):
    workspace = root / 'work'
    workspace.mkdir()
    (workspace / 'fixture.txt').write_text(bench.RESULT)
    paths = {k: folder / f'proteus-{v[0]}-module' for k, v in bench.MODULES.items()}
    paths['core'] = folder / 'proteus'
    # Create an old writer checkpoint using actual old components, then
    # reopen it in a fresh process with no legacy telemetry to lean on.
    opening = {key: previous / path.name for key, path in paths.items()} if previous else paths
    env = bench.environment(root, previous or folder)
    desc, memory, ids, _, _ = seed(opening['storage'], env, workspace, MIB // 2, False)
    session = desc['local_path']
    before, controls, hidden, notes = [], None, (), ''
    stats = []
    initial = None
    with ThreadingHTTPServer(('127.0.0.1', 0), bench.FakeModel) as model, ThreadPoolExecutor(1) as pool:
        model.arrivals, model.answers = queue.Queue(), queue.Queue()
        worker = threading.Thread(target=model.serve_forever, daemon=True)
        worker.start()
        try:
            with bench.backend(opening, root, env, workspace, session, model) as server:
                pending = pool.submit(server.post, '/send', id='prefix', session_dir=session, text=bench.PROMPT)
                for step in range(STEPS):
                    _, data = bench.await_request(model, pending)
                    items, routing = verify(data, desc['session']['session_id'], step, hidden, notes)
                    require(controls is None or wire(routing) == wire(controls), f'changed request controls at step {step}')
                    controls = routing
                    # Compare serialized items too: mapping equality alone ignores key order.
                    common = shared(list(map(wire, before)), list(map(wire, items)))
                    prefix = sum(item.get('type') == 'function_call_output' for item in items[:common])
                    if step and step - 1 not in EDITS:
                        require(common == len(before), f'append rewrote earlier input at {step}')
                    if step - 1 in EDITS:
                        require(common >= 3, 'OCM changed the header or user prompt')
                        require(prefix >= {5: 2, 7: 2, 9: 4, 11: 0, 13: 0, 15: 2}[step],
                                f'OCM changed an unrelated early pair at {step}')
                    stats.append(dict(step=step, shared_items=common, shared_pairs=prefix, items=len(items)))
                    receipts = sum('Previous input=' in str(item) for item in items)
                    require(receipts == (step - len(hidden) if with_usage else 0),
                            f'wrong visible receipt count: step={step}, usage={with_usage}, count={receipts}')
                    # A second receipt file would let a warm run pass but silently
                    # lose the original prefix when moving the session to a new host.
                    if not previous:
                        require(not (memory / 'step-usage.json').exists(), 'hook wrote a shadow usage history')
                    if with_usage:
                        for i in range(step):
                            stamp = f'Previous input={8_000 + 256*i} tokens, cached={7_800 + 256*i}.'
                            require(data.count(stamp.encode()) == int(i not in hidden),
                                    f'wrong step association: step={step}, group={i}')
                    if step == min(EDITS):
                        initial = items
                    if step == max(EDITS) + 1:
                        require(wire(items[:len(initial)]) == wire(initial), 'restore changed the original prompt prefix')
                    before = items
                    if step in EDITS:
                        edit(memory, ids, step)
                        hidden, notes = EDITS[step]
                    if with_usage:
                        # Give each previous tool group a distinct immutable meter.
                        model.fixture_usage = dict(input_tokens=8_000 + 256 * step, output_tokens=23,
                                                   input_tokens_details=dict(cached_tokens=7_800 + 256 * step))
                    model.answers.put(bench.final_answer() if step + 1 == STEPS else bench.next_call(step))
                require(pending.result(timeout=60)['ok'], 'prefix run did not finish')
            # Compromised or stale disposable telemetry cannot supply usage for an
            # execution backed by the authoritative response projection.
            legacy = memory / 'step-usage.json'
            if previous:
                require(legacy.exists(), 'previous build did not produce legacy usage')
                env['PATH'] = f'{folder}:/usr/bin:/bin'
            legacy.write_bytes(b'not valid usage')
            with bench.backend(paths, root, env, workspace, session, model) as server:
                pending = pool.submit(server.post, '/send', id='resume', session_dir=session, text=bench.PROMPT)
                _, data = bench.await_request(model, pending)
                items, routing = verify(data, desc['session']['session_id'], STEPS - 1, (), '')
                require(wire(items[:len(before)]) == wire(before), 'cold continuation lost the visible prefix')
                require(legacy.read_bytes() == b'not valid usage', 'legacy file changed on resume')
                require(routing['client_metadata']['turn_id'] != controls['client_metadata']['turn_id'],
                        'fixture did not start a fresh turn')
                model.answers.put(bench.final_answer())
                require(pending.result(timeout=60)['ok'], 'cold continuation failed')
        finally:
            model.answers.put(None)
            model.shutdown()
            worker.join()
    return dict(samples=stats, route='session', cold_prefix_items=len(before))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--bin-dir', type=Path, required=True)
    parser.add_argument('--work-dir', type=Path)
    parser.add_argument('--previous-bin-dir', type=Path, help='also open a session made by a pre-index usage build')
    args = parser.parse_args()
    require(os.getenv('PROTEUS_FORGE_VERSION'), 'run through scripts/with-forge')
    results = {}
    for variant in ('plain', 'metered'):
        with tempfile.TemporaryDirectory(prefix='prefix-', dir=args.work_dir) as tmp:
            results[variant] = run(Path(tmp).resolve(), args.bin_dir.resolve(strict=True),
                                   with_usage=variant == 'metered')
    if args.previous_bin_dir:
        with tempfile.TemporaryDirectory(prefix='upgrade-', dir=args.work_dir) as tmp:
            results['upgrade'] = run(Path(tmp).resolve(), args.bin_dir.resolve(strict=True),
                                     with_usage=True, previous=args.previous_bin_dir.resolve(strict=True))
    print(json.dumps(results))


if __name__ == '__main__':
    main()
