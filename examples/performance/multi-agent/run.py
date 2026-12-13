#!/usr/bin/env python3
"""Measure actual AgentControl peers on synthetic local data, without model services."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import signal
import sqlite3
from contextlib import closing
import statistics
import subprocess
import threading
import time

from proc import Tree, table

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[2]


def digest(path):
    with path.open('rb') as stream:
        return hashlib.file_digest(stream, 'sha256').hexdigest()


def config(module, delay_ms, storage):
    command = json.dumps(str(module))
    return f'''active_provider = "fake"
[providers.fake]
provider = "fake"
model = "fake-tool-model"
stream = true
[modules]
workflow = "coding.codex_loop"
context = "codex_context"
policy = "allow_all"
session_storage = "conversation"
hooks = ["codex_compact"]
[components.session-storage]
command = {json.dumps(str(storage))}
[components.session-storage.exports.session_storage.conversation]
[components.reference-model]
command = {command}
[components.reference-model.exports.model.fake]
[components.reference-workflow]
command = {command}
[components.reference-workflow.exports.workflow."coding.codex_loop"]
[components.reference-context]
command = {command}
[components.reference-context.exports.context.codex_context]
[components.reference-capabilities]
command = {command}
[components.reference-capabilities.exports.policy.allow_all]
[components.reference-capabilities.exports.hook.codex_compact]
[components.reference-capabilities.exports.tool.file_tools]
[module_config.model.fake]
implementation = "fake"
stream_delay_ms = {delay_ms}
[module_config.context.codex_context]
providers = ["environment"]
max_context_bytes = 60000
[module_config.hook.codex_compact]
trigger_tokens = 10000000
[tools]
enabled = ["read_file"]
[agent_control]
surface = "none"
roles = []
[event_log]
path = ".proteus/events.jsonl"
'''


def verified_journals(work, observations, peers, rounds, expected_payload):
    journals = sorted((work/'config/sessions').rglob('conversation.sqlite'))
    assert len(journals) == peers, f'{len(journals)} journals, expected {peers}'
    result, seen_sessions, verified_turns = [], set(), set()
    expected_answer = f'Fake final answer after tool result:\n{expected_payload}'
    for journal in journals:
        original = hashlib.sha256()
        opened, settled, owners = set(), set(), set()
        with closing(sqlite3.connect(journal.as_uri() + '?mode=ro', uri=True)) as db:
            for (blob,) in db.execute('SELECT payload FROM journal ORDER BY sequence'):
                original.update(blob)
                record = json.loads(blob[48:])
                record.update(record.pop('entry'))
                owner = (record['session_id'], record['thread_id'])
                owners.add(owner)
                key = (*owner, record['turn_id'])
                if record['kind'] == 'turn_opened':
                    assert key[-1] and key not in opened, 'duplicate or missing opened turn'
                    opened.add(key)
                elif record['kind'] == 'turn_settled':
                    assert key in opened and key not in settled, 'settlement without one open turn'
                    value = record['payload']
                    assert value['status'] == 'success' and value['error'] is None
                    assert value['output']['text'] == expected_answer, 'incorrect persisted answer'
                    settled.add(key)
        assert len(owners) == 1, 'journal must belong to exactly one peer session and thread'
        session, _ = owners.pop()
        assert session not in seen_sessions, 'duplicate peer session'
        seen_sessions.add(session)
        assert opened == settled and len(settled) == rounds, f'expected {rounds} settled turns'
        for key in settled:
            events = observations.get(key, [])
            assert [kind for kind, _ in events] == [
                'ModelRequestPrepared', 'ToolCallRequested', 'ToolFinished',
                'ModelResponseReceived', 'ModelRequestPrepared', 'ModelResponseReceived', 'TurnFinished',
            ], 'unexpected model/tool/turn sequence'
            call = events[1][1]['call']
            tool = events[2][1]['result']
            assert call['name'] == 'read_file' and call['args'] == {'path': 'payload.txt'}
            assert tool['call_id'] == call['id'] and tool['ok'], 'incorrect tool call result'
            assert tool['output'] == expected_payload, 'incorrect tool payload'
            assert events[-1][1]['output']['text'] == expected_answer, 'incorrect final answer'
        verified_turns.update(settled)
        before = original.hexdigest()
        with closing(sqlite3.connect(journal.as_uri() + '?mode=ro', uri=True)) as db:
            reread = hashlib.sha256()
            for (blob,) in db.execute('SELECT payload FROM journal ORDER BY sequence'):
                reread.update(blob)
            assert before == reread.hexdigest(), 'verification changed journal records'
        result.append(dict(bytes=journal.stat().st_size, sha256=before,
                           settled_turns=len(settled), recorded_round_trips=len(settled)))
    assert verified_turns == observations.keys(), 'runtime turns differ from journal settlements'
    return result


def runtime_observations(work, peers):
    observations, model_events = {}, []
    kinds = {'ModelRequestPrepared', 'ModelResponseReceived', 'ToolCallRequested', 'ToolFinished', 'TurnFinished'}
    model_kinds = {'ModelRequestPrepared', 'ModelResponseReceived'}
    # Preserve append order per turn. Only model timestamps are needed for overlap.
    with (work/'config/.proteus/events.jsonl').open() as stream:
        for line in stream:
            record = json.loads(line)
            kind, value = next(iter(record['event'].items()))
            if kind in kinds:
                key = (record['session_id'], record['thread_id'], record['turn_id'])
                observations.setdefault(key, []).append((kind, value))
                if kind in model_kinds:
                    model_events.append((record['timestamp_ms'], key[:2], kind))
    active = set()
    maximum = 0
    calls = 0
    # Wall-clock time is shared by local processes; keep append order for ties.
    for _, key, kind in sorted(model_events, key=lambda event: event[0]):
        if kind == 'ModelRequestPrepared':
            assert key not in active, 'overlapping requests inside one sequential fake peer'
            active.add(key)
            calls += 1
            maximum = max(maximum,len(active))
        else:
            assert key in active, 'response without a request'
            active.remove(key)
    assert not active and maximum == peers, f'only {maximum}/{peers} concurrent model calls'
    return observations, dict(maximum_in_flight=maximum,model_calls=calls)


def cleanup(process, tree):
    tree.sample()
    for force in (False,True):
        current = table()
        alive = [pid for pid,start in tree.owned.items()
                 if pid in current and current[pid]['start_ticks']==start]
        if not alive:
            break
        for pid in reversed(alive):
            try: os.kill(pid,signal.SIGKILL if force else signal.SIGTERM)
            except ProcessLookupError: pass
        if process.poll() is None:
            try: os.killpg(process.pid,signal.SIGKILL if force else signal.SIGTERM)
            except ProcessLookupError: pass
        try: process.wait(timeout=5)
        except subprocess.TimeoutExpired: pass
        time.sleep(.1)


def measure(args, peers, repeat):
    work = args.output/f'peers-{peers}-repeat-{repeat}'
    assert not work.exists(), f'refusing to overwrite evidence: {work}'
    workspace = work/'workspace'
    configs = work/'config/configs'
    workspace.mkdir(parents=True)
    configs.mkdir(parents=True)
    (work/'home').mkdir()
    (work/'xdg').mkdir()
    payload = ('SYNTHETIC_PAYLOAD_'+('0123456789abcdef'*1024*args.payload_kib))[:args.payload_kib*1024]
    (workspace/'payload.txt').write_text(payload)
    (workspace/'AGENTS.md').write_text('Synthetic local resource benchmark.\n')
    profile = configs/'peer.toml'
    profile.write_text(config(args.module, args.delay_ms, args.storage))
    idle_cap = peers if args.idle_cap is None else args.idle_cap
    driver_input = dict(binary=str(args.binary),config=str(profile),workspace=str(workspace),
                        peers=peers,rounds=args.rounds,idle_cap=idle_cap)
    path = work/'input.json'
    path.write_text(json.dumps(driver_input,indent=2)+'\n')
    env = os.environ.copy()
    env.update(PROTEUS_CONFIG_HOME=str(work/'config'), PROTEUS_HOME=str(work/'home'),
               HOME=str(work/'home'),
               XDG_CONFIG_HOME=str(work/'xdg'), PROTEUS_TEST_REFERENCE_MODULE=str(args.module),
               NO_PROXY='localhost,127.0.0.1,::1', no_proxy='localhost,127.0.0.1,::1')
    events = []
    with (work/'driver.stderr.log').open('w') as error:
        process = subprocess.Popen([str(args.driver),str(path)],cwd=workspace,env=env,
                                   stdout=subprocess.PIPE,stderr=error,text=True,start_new_session=True)
        tree = Tree(process.pid)

        def read_events():
            with (work/'events.jsonl').open('w') as output:
                for line in process.stdout:
                    output.write(line)
                    output.flush()
                    events.append(json.loads(line))

        reader = threading.Thread(target=read_events,daemon=True)
        reader.start()
        start = time.monotonic()
        samples = []
        try:
            while process.poll() is None:
                samples.append(dict(elapsed_s=time.monotonic()-start,
                                    phase=events[-1]['phase'] if events else 'launch',**tree.sample()))
                if samples[-1]['pss_swap_kib'] > args.max_pss_mib*1024:
                    raise MemoryError(f'sampled PSS+SwapPss exceeded {args.max_pss_mib} MiB')
                if time.monotonic()-start > args.timeout:
                    raise TimeoutError('benchmark driver deadline exceeded')
                time.sleep(args.interval)
            reader.join(timeout=5)
            assert process.returncode == 0, (work/'driver.stderr.log').read_text()[-3000:]
            current = table()
            assert not any(pid in current and current[pid]['start_ticks']==ticks
                           for pid,ticks in tree.owned.items()), 'owned descendants survived driver teardown'
        finally:
            cleanup(process,tree)
            (work/'samples.json').write_text(json.dumps(samples,indent=2)+'\n')
    assert any(e['phase']=='done' for e in events), 'missing driver completion'
    last = tree.sample()
    assert not last['processes'], 'owned descendants survived driver teardown'
    observations, overlap = runtime_observations(work,peers)
    verification = verified_journals(work,observations,peers,args.rounds,payload)
    assert overlap['model_calls']==peers*args.rounds*2, overlap
    resident = [s['pss_swap_kib'] for s in samples if s['phase']=='resident_idle']
    teardown = [s['pss_swap_kib'] for s in samples if s['phase']=='teardown']
    result = dict(peers=peers,repeat=repeat,idle_cap=idle_cap,rounds=args.rounds,
        payload_bytes=len(payload.encode()),sampled_peak_pss_swap_mib=max(s['pss_swap_kib'] for s in samples)/1024,
        resident_pss_swap_mib=statistics.median(resident)/1024 if resident else None,
        teardown_pss_swap_mib=statistics.median(teardown)/1024 if teardown else None,
        elapsed_seconds=events[-1]['elapsed_ms']/1000,io_and_cpu=tree.totals(),
        events=events,samples=samples,journals=verification,model_overlap=overlap,status='passed')
    (work/'report.json').write_text(json.dumps(result,indent=2)+'\n')
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--driver',type=Path,default=ROOT/'target/release/examples/multiagent_perf')
    parser.add_argument('--binary',type=Path,required=True)
    parser.add_argument('--module',type=Path,required=True)
    parser.add_argument('--storage',type=Path,help='JSONL worker (default: beside --module)')
    parser.add_argument('--output',type=Path,required=True)
    parser.add_argument('--counts',type=int,nargs='+',default=[1,5,10])
    parser.add_argument('--rounds',type=int,default=3)
    parser.add_argument('--repeats',type=int,default=1)
    parser.add_argument('--payload-kib',type=int,default=32)
    parser.add_argument('--delay-ms',type=int,default=500)
    parser.add_argument('--idle-cap',type=int)
    parser.add_argument('--interval',type=float,default=.2)
    parser.add_argument('--timeout',type=int,default=180)
    parser.add_argument('--max-pss-mib',type=int,default=4096)
    args = parser.parse_args()
    if args.storage is None:
        args.storage = args.module.parent/'proteus-session-storage-module'
    for key in ('driver','binary','module','storage'):
        path = getattr(args,key).resolve()
        assert path.is_file() and os.access(path, os.X_OK),path
        setattr(args,key,path)
    args.output=args.output.resolve()
    assert all(1<=count<=10 for count in args.counts)
    assert 1<=args.rounds<=20 and 1<=args.payload_kib<=128 and args.repeats>=1
    assert args.interval>=.05 and 0<args.timeout<=600 and 0<args.max_pss_mib<=8192
    assert 0<args.delay_ms<=5000 and (args.idle_cap is None or 0<=args.idle_cap<=10)
    if args.output.exists() and any(args.output.iterdir()):
        raise FileExistsError(f"refusing to overwrite evidence: {args.output}")
    args.output.mkdir(parents=True,exist_ok=True)
    manifest={key:dict(path=str(getattr(args,key)),sha256=digest(getattr(args,key))) for key in ('driver','binary','module','storage')}
    (args.output/'binaries.json').write_text(json.dumps(manifest,indent=2)+'\n')
    results=[]
    for repeat in range(args.repeats):
        for peers in args.counts:
            result=measure(args,peers,repeat)
            results.append({key:value for key,value in result.items() if key not in ('events','samples')})
            print(json.dumps({key:result[key] for key in ('peers','repeat','sampled_peak_pss_swap_mib','resident_pss_swap_mib','teardown_pss_swap_mib')},indent=2),flush=True)
    report=dict(status='passed',binaries=manifest,runs=results,
        scope='Parent AgentControl control plane plus real Core stdio peers; no GUI/root inference, fake model, real Rust workflow/context/hook/file tool. Warm OS cache. Sampled peaks and last-seen /proc counters are lower bounds, not exact peaks or allocation counts. IO wchar includes protocol traffic as well as file writes.')
    (args.output/'report.json').write_text(json.dumps(report,indent=2)+'\n')


if __name__=='__main__':
    main()
