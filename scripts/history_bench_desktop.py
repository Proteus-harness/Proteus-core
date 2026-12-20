"""Private CPU display and real native client attached to the benchmark Core."""

from contextlib import ExitStack, contextmanager
import json
import os
from pathlib import Path
import select
import shutil
import signal
import subprocess
import tempfile
import threading
import time

import history_bench_probe as probe
from history_bench_seed import require


STAGES = {"backend.ready", "chat.snapshot.applied", "chat.transcript.render", "chat.transcript.layout"}
SETTLE_MS = 150
STARTUP_SETTLE_MS = 1000
GEOMETRY = "1440x930"
FIXED_TAIL = 200


def native_binary(folder):
    for tool in ("weston", "Xwayland", "dbus-daemon", "xdotool"):
        require(shutil.which(tool, path="/usr/bin:/bin"), f"--desktop requires {tool}")
    require((folder.parent / "share/extensions").is_dir(), "--desktop requires bundled share/extensions")
    return folder / "proteus-native"


def spawn(stack, env, cwd, args, **options):
    # Never inherit the user's display, bus, profile, stdin or application logs.
    options.setdefault("stdout", subprocess.DEVNULL)
    options.setdefault("stderr", subprocess.DEVNULL)
    proc = subprocess.Popen(args, env=env, cwd=cwd, stdin=subprocess.DEVNULL,
                            start_new_session=True, **options)

    def stop():
        if proc.poll() is None:
            os.killpg(proc.pid, signal.SIGTERM)
            try:
                proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                os.killpg(proc.pid, signal.SIGKILL)
                proc.wait()
        for stream in (proc.stdout, proc.stderr):
            if stream:
                stream.close()

    stack.callback(stop)
    return proc


def private_display(stack, env, work, binary):
    runtime = Path(stack.enter_context(tempfile.TemporaryDirectory(dir=work, prefix="display-")))
    wayland = "wayland-bench"
    env = dict(env, PATH="/usr/bin:/bin", XDG_RUNTIME_DIR=str(runtime), XDG_SESSION_TYPE="x11",
               LIBGL_ALWAYS_SOFTWARE="true", GALLIUM_DRIVER="llvmpipe", LP_NUM_THREADS="2",
               VK_LOADER_DRIVERS_SELECT="*lvp*", DBUS_SYSTEM_BUS_ADDRESS=f"unix:path={runtime}/absent",
               PROTEUS_BIN=str(binary.parent / "proteus"), PROTEUS_STARTUP_TRACE="1",
               PROTEUS_EXTENSIONS_DIR=str(binary.parent.parent / "share/extensions"))
    mesa = Path("/usr/share/glvnd/egl_vendor.d/50_mesa.json")
    if mesa.exists():
        env["__EGL_VENDOR_LIBRARY_FILENAMES"] = str(mesa)
    # No service directories: the private bus must not activate desktop portals
    # (including the document portal's FUSE mount) or other login services.
    bus_config = runtime / "dbus.conf"
    bus_config.write_text('''<busconfig>
      <type>session</type><listen>unix:tmpdir=/tmp</listen><auth>EXTERNAL</auth>
      <policy context="default">
        <allow send_destination="*"/><allow receive_sender="*"/><allow own="*"/>
      </policy>
    </busconfig>''')
    bus = spawn(stack, env, runtime, ["dbus-daemon", f"--config-file={bus_config}", "--nofork", "--print-address=1",
                                     f"--address=unix:path={runtime}/bus"], stdout=subprocess.PIPE)
    require(select.select([bus.stdout], [], [], 10)[0], "private D-Bus readiness timeout")
    address = bus.stdout.readline().decode().strip()
    require(address.startswith(f"unix:path={runtime}/bus"), "private D-Bus did not start")
    env["DBUS_SESSION_BUS_ADDRESS"] = address
    weston = spawn(stack, env, runtime, ["weston", "--backend=headless", "--renderer=pixman", "--fake-seat",
                                        "--no-config", "--idle-time=0", "--width=1536", "--height=1000",
                                        f"--socket={wayland}"])
    deadline = time.monotonic() + 10
    while not (runtime / wayland).is_socket():
        require(weston.poll() is None and time.monotonic() < deadline,
                "private Weston failed (need headless, pixman and --fake-seat)")
        time.sleep(0.05)

    # Xauthority FamilyWild with an empty display number: Xwayland chooses a free
    # display via -displayfd. The cookie lives only in this private directory.
    auth = runtime / "Xauthority"
    fields = (b"", b"", b"MIT-MAGIC-COOKIE-1", os.urandom(16))
    auth.write_bytes(b"\xff\xff" + b"".join(len(v).to_bytes(2, "big") + v for v in fields))
    env["XAUTHORITY"] = str(auth)
    xwayland = spawn(stack, dict(env, WAYLAND_DISPLAY=wayland), runtime,
                     ["Xwayland", "-displayfd", "1", "-geometry", GEOMETRY, "-nolisten", "tcp",
                      "-glamor", "off", "-noreset", "-auth", str(auth)], stdout=subprocess.PIPE)
    require(select.select([xwayland.stdout], [], [], 15)[0], "private Xwayland readiness timeout")
    # Xwayland can send the number and newline in two writes; closing its pipe
    # after just the digits can make an otherwise ready X server abort.
    number = xwayland.stdout.readline(16)
    require(number.endswith(b"\n") and number.strip().isdigit() and xwayland.poll() is None,
            "private Xwayland failed")
    env["DISPLAY"] = f":{int(number)}"
    return env, [weston, xwayland, bus]


class Desktop:
    def __init__(self, process, display):
        self.process = process
        self.display = display
        self.stages = {}
        self.window = None
        self.ready = threading.Event()
        threading.Thread(target=self.trace, daemon=True).start()

    def trace(self):
        # Consume stderr throughout the run; retain only whitelisted numbers.
        for line in self.process.stderr:
            kind, _, data = line.partition(b" ")
            if kind not in (b"PROTEUS_STARTUP", b"PROTEUS_HISTORY"):
                continue
            try:
                item = json.loads(data)
                if kind == b"PROTEUS_HISTORY":
                    self.window = {k: int(item[k]) for k in ("start", "rows", "payload_bytes", "live_rows")}
                elif item["stage"] in STAGES:
                    self.stages[item["stage"]] = float(item["elapsed_ms"])
            except (KeyError, TypeError, ValueError):
                continue
            if self.stages.keys() == STAGES and self.window and self.window["rows"]:
                self.ready.set()

    def check(self):
        for proc in [self.process, *self.display]:
            code = proc.poll()
            if code is not None:
                raise RuntimeError(f"{Path(proc.args[0]).name} exited ({code}); "
                                   f"startup stages={sorted(self.stages)}, history window={self.window}")

    def wait(self, env):
        deadline = time.monotonic() + 120
        while not self.ready.wait(0.1):
            self.check()
            if time.monotonic() >= deadline:
                raise TimeoutError(f"Desktop not ready; missing {sorted(STAGES - self.stages.keys())}, "
                                   f"history window={self.window}")
        self.check()
        visible = subprocess.run(["xdotool", "search", "--onlyvisible", "--name", "[Pp]roteus"],
                                 env=env, capture_output=True, timeout=5)
        require(visible.returncode == 0 and visible.stdout.strip(), "no visible native window on private Xwayland")
        # The extension processes start lazily, after the first transcript frame.
        time.sleep(STARTUP_SETTLE_MS / 1000)
        self.check()

    def sample(self, core_pid):
        # Attach mode gives two disjoint process trees. Never sum independently
        # collected medians or include the compositor, D-Bus, fake model or driver.
        time.sleep(SETTLE_MS / 1000)
        self.check()
        start = time.monotonic()
        core = probe.sample(core_pid)
        ui = probe.sample(self.process.pid)
        self.check()
        require(core["processes"].keys().isdisjoint(ui["processes"]), "overlapping Desktop and Core PIDs")
        for row in ui["processes"].values():
            row["desktop_tree"] = True
        return dict(processes=core["processes"] | ui["processes"], desktop_pid=self.process.pid, core_pid=core_pid,
                    desktop_tree_kib=ui["pss_swap_kib"], core_tree_kib=core["pss_swap_kib"],
                    pss_kib=core["pss_kib"] + ui["pss_kib"], swap_pss_kib=core["swap_pss_kib"] + ui["swap_pss_kib"],
                    pss_swap_kib=core["pss_swap_kib"] + ui["pss_swap_kib"], history_window=self.window,
                    sample_ms=round((time.monotonic() - start) * 1000, 3))


@contextmanager
def attach(binary, root, env, workspace, server):
    with ExitStack() as stack:
        client_env, display = private_display(stack, env, root, binary)
        process = spawn(stack, client_env, workspace,
                        [binary, workspace, "--agent", "proteus", "--origin", server.origin, "--token", server.token],
                        stderr=subprocess.PIPE)
        desktop = Desktop(process, display)
        desktop.wait(client_env)
        yield desktop


def budget(cases):
    limit = 300 * 1024
    metrics = {}
    for label, case in cases.items():
        samples = [*case["warmup"], *case["rows"]]
        samples.extend(p for p in case.values() if isinstance(p, dict) and "processes" in p)
        metrics[label] = dict(case["summary"]["pss_swap_kib"],
                              max_observed_kib=max(s["pss_swap_kib"] for s in samples),
                              warm_above=sum(r["pss_swap_kib"] > limit for r in case["rows"]),
                              count=len(case["rows"]))
    failures = [k for k, v in metrics.items() if v["median"] > limit]
    return dict(status="fail" if failures else "pass", metric="warm_tree_median_pss_swap_kib", limit_kib=limit,
                cases=metrics, failures=failures, p95_above=[k for k, v in metrics.items() if v["p95"] > limit])
