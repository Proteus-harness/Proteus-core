"""Two live synthetic sessions, one HTTP Core. Closing an SSE client does not delete a chat."""
import argparse
from contextlib import ExitStack
from http.client import HTTPConnection
import json
import os
from pathlib import Path
import queue
import secrets
import socket
import statistics
import subprocess
import tempfile
import threading
import time
from urllib.parse import quote, urlsplit

from fixtures import profile
from journal import canonical_paths, digest, seed_summary
from measurement import Tree, cleanup
from resume_idle import check_snapshot


def require(ok, why):
    if not ok:
        raise ValueError(why)


def compare_history_pages(rpc, entry, current):
    """Compare bounded GETs at one checked revision, outside all sampled phases."""
    path = "/history/page?session_dir=" + quote(entry["session_dir"], safe="")
    revision = current["revision"]
    require(isinstance(revision, str) and revision, "missing display revision")
    require(type(current["start"]) is int and type(current["total"]) is int
            and isinstance(current["messages"], list), "invalid default history page")
    path += "&revision=" + quote(revision, safe="")

    def same_rows(left, right):
        # Python equality alone would accept a boolean in place of a number.
        return json.dumps(left, sort_keys=True, allow_nan=False) == json.dumps(right, sort_keys=True, allow_nan=False)

    def read(before, limit):
        status, page = rpc("GET", f"{path}&before={before}&limit={limit}")
        require(status == 200, f"history window before={before} limit={limit}: HTTP {status}")
        start = max(0, before - limit)
        require(page["revision"] == revision and type(page["total"]) is int
                and page["total"] == entry["rows"] and type(page["start"]) is int
                and page["start"] == start and isinstance(page["messages"], list)
                and len(page["messages"]) == before - start,
                "history window revision, count or cursor differs")
        return page["messages"]

    # The Desktop cursor can leave fewer than 100 rows in these small fixtures.
    # Also exercise a full window and an exhausted cursor explicitly.
    windows = []
    for before in (entry["rows"], current["start"], 0):
        wide = read(before, 100)
        newer = read(before, 50)
        older = read(before - 50, 50) if before > 50 else []
        require(same_rows(wide, older + newer), "history window contents differ across limits")
        require([row["message_id"] for row in wide] == entry["ids"][max(0, before - 100):before],
                "history window order differs from the journal")
        if before == entry["rows"]:
            require(same_rows(newer, current["messages"]), "explicit limit=50 differs from the default")
        windows.append(dict(before=before, returned=len(wide), calls_100=1, calls_50=1 + int(before > 50)))
    return dict(default_rows=len(current["messages"]), windows=windows)


def probe(bins, home, *, compare_pages=False):
    config, work = home/"profile", home/"workspace"
    (config/"configs").mkdir(parents=True)
    work.mkdir()
    env = dict(PATH=os.environ.get("PATH","/usr/bin:/bin"), LC_ALL="C.UTF-8")
    for key in ("HOME","PROTEUS_HOME","PROTEUS_CONFIG_HOME","XDG_DATA_HOME","XDG_CONFIG_HOME","XDG_CACHE_HOME"):
        path = home/key
        path.mkdir()
        env[key] = str(path)
    env["PROTEUS_TEST_SESSION_STORAGE_MODULE"] = str(bins["storage"])
    conf = config/"configs"/"bench.toml"
    conf.write_text(profile(bins["reference"], 100, bins["storage"]))
    entries = []
    def canonical(session):
        return {str(k): digest(session/k) for k in canonical_paths(session)} | {"session.json": digest(session/"session.json")}
    for rows in (100,120):
        p = subprocess.run([bins["seeder"],config,work,str(rows),"1"], env=env, cwd=work, check=True,
                           capture_output=True, text=True, timeout=30)
        session = Path(json.loads(p.stdout)["session_dir"]).resolve(strict=True)
        require(session.is_relative_to(config/"sessions"), "unexpected synthetic seed path")
        entries.append(dict(**seed_summary(session,rows,1), session_dir=str(session), durable=canonical(session)))
    a,b = entries
    require(a["session_id"]!=b["session_id"] and a["session_dir"]!=b["session_dir"],"seeds must differ")
    result = {"fixture_rows":[a["rows"],b["rows"]],"phases":{}}
    # Exact descendant executable and PID/start_ticks; never attach to any user process.
    exe = {str(v):k for k,v in bins.items()}
    token = secrets.token_hex(32)
    headers = {"Authorization": "Bearer " + token}
    server = subprocess.Popen([bins["core"],"--config",conf,"--cwd",work,"--resume-session",a["session_dir"],
                "server","http","--host","127.0.0.1","--port","0","--token",token,"--ready-stdout"], env=env, cwd=work,
                stdout=subprocess.PIPE,stderr=subprocess.DEVNULL,text=True)
    tree = Tree(server.pid,root_group="core",classifier=lambda row:exe.get(row.get("exe"),"other"))
    observed = {}
    def sample(phase):
        scans=[]
        ids=[]
        for _ in range(5):
            r=tree.sample(phase)
            require(not r["memory_incomplete_pids"] and not r["memory_unobserved_owned"],"incomplete PSS scan")
            rows=r["processes"]
            require(all(v["group"] in ("core","storage","reference") and exe.get(v["exe"])==v["group"] for v in rows),
                    "unexpected subject executable")
            scans.append(sum(v["Pss"] for v in rows))
            ids.append({(v["group"],v["pid"],v["start_ticks"]) for v in rows})
            time.sleep(.12)
        require(all(x==ids[0] for x in ids),"subject generation changed inside phase")
        require({(r,p,t) for r,p,t in ids[0] if r=="core"}=={("core",server.pid,tree.root_start)},"Core changed")
        observed[phase]=ids[0]
        result["phases"][phase]=dict(samples=len(scans),pss_kib_median=statistics.median(scans),
             role_counts={role:sum(1 for r,_,_ in ids[0] if r==role) for role in ("core","storage","reference")})
    ready=queue.Queue()
    def drain():
        for line in server.stdout:
            try:
                m=json.loads(line)
                if m.get("type")=="http_ready":
                    ready.put(m["origin"])
            except (ValueError, AttributeError):
                continue
    thread=threading.Thread(target=drain, daemon=True)
    thread.start()
    try:
        origin=urlsplit(ready.get(timeout=30))
        require(origin.scheme=="http" and origin.hostname=="127.0.0.1","expected owned loopback Core")
        def rpc(method,path,data=None):
            c=HTTPConnection(origin.hostname,origin.port,timeout=10)
            try:
                c.request(method,path,json.dumps(data) if data is not None else None,
                          (headers | {"Content-Type":"application/json"}) if data is not None else headers)
                r=c.getresponse()
                return r.status,json.loads(r.read())
            finally:
                c.close()
        streams, cursor_state, snapshot_rows = {}, [], []
        def attach(stack,entry):
            c=HTTPConnection(origin.hostname,origin.port,timeout=10)
            stack.callback(c.close)
            c.request("GET","/events?session_dir="+quote(entry["session_dir"],safe=""),headers=headers)
            stream=c.getresponse()
            stack.callback(stream.close)
            require(stream.status==200 and stream.getheader("Content-Type")=="text/event-stream","not a live SSE subscription")
            deadline=time.monotonic()+15
            while time.monotonic()<deadline:
                line=stream.readline(2**20)
                require(line and len(line)<2**20,"no complete SSE frame")
                if line.startswith(b"data: "):
                    event=json.loads(line[6:]).get("event",{})
                    if event.get("type")=="session_snapshot":
                        snap=event["snapshot"]
                        rows=snap["transcript"]
                        rid=entry["session_id"]
                        require(snap["session_id"]==rid and bool(snap["stream_id"])
                                and snap["stream_id"]==streams.setdefault(rid,snap["stream_id"]),
                                "session or live event-stream identity changed")
                        if snap["history"] is None and len(rows)<entry["rows"]:
                            # HTTP admits a provisional tail. Never invent the missing cursor.
                            require([{k:m[k] for k in ("message_id","text")} for m in rows]==entry["tail"],
                                    "wrong provisional tail")
                            cursor_state.append("provisional_tail")
                        else:
                            check_snapshot(snap,entry)
                            cursor_state.append("matched")
                        if compare_pages:
                            snapshot_rows.append(len(rows))
                        return c,stream
            raise TimeoutError("snapshot deadline")
        with ExitStack() as anchors:
            anchor,held=attach(anchors,a)
            sample("A_connected")
            status,ack=rpc("POST","/resume",{"id":"resume-B","session_dir":b["session_dir"]})
            require(status==200 and ack.get("ok") is True and ack.get("id")=="resume-B"
                    and ack["output"]["session_dir"]==b["session_dir"],"wrong B resume ACK")
            with ExitStack() as second:
                client_b,stream_b=attach(second,b)
                sample("A_and_B_connected")
            require(client_b.sock is None and stream_b.closed, "B client remains connected")
            # Only B's client's response/connection closed; not a backend release request.
            sample("A_connected_B_detached")
            require(not held.closed and anchor.sock is not None
                    and anchor.sock.getsockopt(socket.IPPROTO_TCP,socket.TCP_INFO,1)==b"\x01"
                    and rpc("GET","/health")[1].get("ok") is True,"anchor or backend not live")
            with ExitStack() as again:
                # No second POST /resume. This route fails if B was unregistered.
                attach(again,b)
                sample("A_and_B_reconnected")
            # Address A anew to verify its untouched history while the original stream stays open.
            with ExitStack() as check:
                attach(check,a)
        # Strict uncached/cached history/page checks are intentionally outside the PSS phases.
        defaults = []
        for entry in entries:
            status,page=rpc("GET","/history/page?session_dir="+quote(entry["session_dir"],safe=""))
            require(status==200 and bool(page["revision"]) and page["total"]==entry["rows"]
                    and page["start"]==entry["rows"]-len(entry["tail"])
                    and [{k:m[k] for k in ("message_id","text")} for m in page["messages"]]==entry["tail"],
                    "strict page revision, count, cursor or tail differs")
            if compare_pages:
                defaults.append((entry, page))
        if compare_pages:
            result.update(snapshot_rows=snapshot_rows, history_page_comparisons=[
                compare_history_pages(rpc, entry, page) for entry, page in defaults
            ])
        result.update(snapshot_states=cursor_state,strict_pages=2,distinct_streams=len(set(streams.values())))
        require(result["distinct_streams"]==2,"A and B share a stream identity")
        status,_=rpc("POST","/shutdown",{})
        require(status==200 and server.wait(timeout=15)==0,"Core shutdown failed")
    finally:
        cleanup([server],tree)
        server.stdout.close()
        thread.join(timeout=2)
    for entry in entries:
        require(entry["durable"]==canonical(Path(entry["session_dir"])),"durable fixture changed")
    before=observed["A_and_B_connected"]
    result.update(same_core=True,verified_snapshots=4,durable_unchanged=True,
        detach_retained={role:sum(1 for r,_,_ in before & observed["A_connected_B_detached"] if r==role)
                         for role in ("core","storage","reference")},
        reconnect_retained={role:sum(1 for r,_,_ in before & observed["A_and_B_reconnected"] if r==role)
                         for role in ("core","storage","reference")})
    return result


if __name__=="__main__":
    cli=argparse.ArgumentParser(description=__doc__)
    for key in ("core","storage","reference","seeder"):
        cli.add_argument("--"+key,type=Path,required=True)
    bins={k:v.resolve(strict=True) for k,v in vars(cli.parse_args()).items()}
    compare = os.environ.get("PROTEUS_BENCH_COMPARE_HISTORY_PAGES", "0")
    require(compare in ("0", "1"), "PROTEUS_BENCH_COMPARE_HISTORY_PAGES must be 0 or 1")
    with tempfile.TemporaryDirectory(prefix="history-sse-") as tmp:
        report=probe(bins,Path(tmp),compare_pages=compare == "1")
    report["binary_sha256"]={k:digest(p) for k,p in bins.items()}
    print(json.dumps(report,indent=2))
