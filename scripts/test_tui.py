#!/usr/bin/env python3
"""Real terminal and Core test, isolated from the user's tmux and profiles."""
import argparse
import json
import os
import re
import shlex
import shutil
import signal
import subprocess
import sys
import tempfile
import time
from pathlib import Path

FIXTURES = Path(__file__).resolve().parents[1] / "crates/proteus-core/tests/fixtures"


def profile(modules):
    def component(name, slot, export):
        binary = modules / f"proteus-{name}-module"
        if not binary.is_file():
            raise SystemExit(f"Missing fixture dependency: {binary}")
        return {"command": str(binary), "exports": {slot: {export: {}}}}

    def fixture(name, exports):
        return {"command": sys.executable, "args": ["-B", str(FIXTURES / name)], "exports": exports}

    return {
        "model": "test",
        "models": {"test": {"provider": "tui_fixture", "model": "Atlas", "stream": True}},
        "agent_control": {"surface": "none", "roles": []},
        "modules": {"workflow": "coding.codex_loop", "context": "simple",
                    "session_storage": "conversation", "policy": "probe.policy"},
        "permissions": {"mode": "normal"},
        "tools": {"enabled": ["request_user_input", "probe_command"]},
        "commands": {"hello": {"description": "Greeting", "prompt": "Привет $ARGUMENTS"}},
        "components": {
            "storage": component("session-storage", "session_storage", "conversation"),
            "workflow": component("coding-workflow", "workflow", "coding.codex_loop"),
            "context": component("context-pack", "context", "simple"),
            "model": fixture("tui_model.py", {"model": {"tui_fixture": {}}}),
            "probe": fixture("process_commands.py", {"tool": {"probe.commands": {}},
                                                      "policy": {"probe.policy": {}}}),
        },
    }


def effort_profile(modules):
    # A second, catalog-configurable model/v14 fixture. No provider,
    # account, or change to the streaming and question fixture is needed.
    value = profile(modules)
    value["components"]["model"]["args"] = ["-B", str(FIXTURES / "process_model.py")]
    value["module_config"] = {"model": {"tui_fixture": {
        "descriptor": {"adapter_id": "tui_fixture", "hosted_tools": [], "capabilities": {
            "supports_tools": True, "supports_parallel_tool_calls": False,
            "supports_freeform_tools": False, "supports_streaming": True,
            "supports_json_schema": False, "supports_system_role": True,
            "supports_developer_role": True, "supports_cache_hints": False,
            "supports_reasoning_config": True, "supports_image_input": False,
            "supports_file_input": False, "provider_hosted_tools": [],
            "max_input_tokens": 16_000, "max_output_tokens": 2_048,
        }},
        "catalog": {"models": [{
            "id": "Atlas", "display_name": "Atlas", "description": None, "hidden": False,
            "reasoning_efforts": ["low", "future"], "default_reasoning_effort": "low",
        }]},
    }}}
    return value


class Terminal:
    """One private tmux server and one PTY shared across cold launches."""

    def __init__(self, root, binary, settings, client):
        self.work = root / "Проект + &"
        self.work.mkdir(parents=True)
        self.home = root / "home"
        config = self.home / "configs/fixture.json"
        config.parent.mkdir(parents=True)
        config.write_text(json.dumps(settings))
        self.env = {
            "HOME": str(self.home), "LANG": "C.UTF-8", "TERM": "xterm-256color",
            "COLORTERM": "truecolor", "SHELL": "/bin/sh", "PATH": os.defpath,
            "XDG_CONFIG_HOME": str(self.home / ".config"), "XDG_STATE_HOME": str(self.home / ".state"),
            "XDG_DATA_HOME": str(self.home / ".data"), "XDG_CACHE_HOME": str(self.home / ".cache"),
        }
        if client:
            self.env["PROTEUS_TUI_CLIENT"] = str(client)
        self.base_args = [str(binary), "--config", str(config)]
        self.tmux = [shutil.which("tmux"), "-f", "/dev/null", "-S", str(root / "tmux.sock")]
        self.pane = "test:0.0"
        self.number = 0

    def run(self, *args, check=True):
        return subprocess.run(self.tmux + list(args), cwd=self.work, env=self.env, text=True, check=check,
                              stdout=subprocess.PIPE, timeout=6).stdout

    def command(self, project=None):
        return [*self.base_args, "--cwd", str(project or self.work)]

    def start(self, *options, resume=None, project=None):
        project = project or self.work
        command = self.command(project)
        if resume is not None:
            command.extend(["--resume-session", str(resume)])
        command.extend(["tui", *options])
        self.number += 1
        (project / "tui.pid").unlink(missing_ok=True)
        child = shlex.join(["sh", "-c", 'echo $$ > tui.pid; exec "$@"', "tui", *command])
        # The marker belongs to this launch only. The shell keeps the PTY alive
        # after exit so a failed restoration or an error is visible to the test.
        wrapper = (
            f'before=$(stty -g) || exit 90; {child}; status=$?; '
            'if test "$(stty -g)" = "$before"; then tty=restored; else tty=changed; fi; '
            f'echo "tty-$tty-{self.number}-$status"; read stop'
        )
        if self.number == 1:
            self.run("new-session", "-d", "-s", "test", "-c", str(project), "-x", "144", "-y", "37", wrapper)
            self.run("set-option", "-g", "status", "off")
        else:
            self.run("respawn-pane", "-k", "-t", self.pane, "-c", str(project), wrapper)

    def wait(self, *expected, absent=(), match=None, timeout=20):
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            text = self.run("capture-pane", "-p", "-t", self.pane)
            if (all(part in text for part in expected) and not any(part in text for part in absent)
                    and (match is None or match(text))):
                return text
            if re.search(rf"tty-(?:changed|restored)-{self.number}-\d+", text):
                break
            time.sleep(0.035)
        raise AssertionError(f"Expected {expected!r} without {absent!r} on launch {self.number}:\n{text}")

    def restored(self, code=0):
        return self.wait(f"tty-restored-{self.number}-{code}")

    def exit(self):
        self.keys("C-c")
        return self.restored()

    def exit_with_id(self):
        footer = self.exit()
        match = re.search(r"proteus tui -s (ses_[a-zA-Z0-9_]+)", footer)
        assert match, footer
        return match.group(1)

    def keys(self, *names):
        self.run("send-keys", "-t", self.pane, *names)

    def text(self, value):
        self.run("send-keys", "-t", self.pane, "-l", value)

    def send(self, value):
        self.text(value)
        self.keys("Enter")

    def resize(self, width, height):
        self.run("resize-window", "-t", "test", "-x", str(width), "-y", str(height))

    def cursor(self):
        value = self.run("display-message", "-p", "-t", self.pane,
                         "#{cursor_x} #{cursor_y} #{cursor_flag}")
        return tuple(map(int, value.split()))

    def cursor_after(self, value):
        # The test strings have one terminal cell per character. Inspect the
        # physical cursor in tmux, including after the terminal is resized.
        def matches(text):
            x, y, visible = self.cursor()
            lines = text.splitlines()
            return visible and y < len(lines) and lines[y][:x].endswith(value)
        self.wait(value, match=matches)

    def close(self):
        self.run("kill-server", check=False)


def exercise_chat(t):
    t.start()
    t.wait("Atlas tui_fixture", "ctrl+p commands")
    t.keys("C-p")
    t.wait("Search commands", "Switch model")
    t.text("hello")
    t.wait("/hello", "Greeting", absent=("Switch model",))
    t.keys("Enter")
    t.wait("Atlas tui_fixture", "/hello", absent=("Greeting", "esc interrupt"))
    t.keys("C-u")
    t.wait("Atlas tui_fixture", absent=("/hello",))
    t.text("курсор")
    t.cursor_after("курсор")
    t.resize(48, 13)
    t.wait("Atlas tui_fixture", match=lambda text: len(text.splitlines()) == 13)
    t.cursor_after("курсор")
    t.keys("C-c")
    t.wait("Atlas tui_fixture", absent=("курсор",))
    t.resize(144, 37)
    t.wait("ctrl+p commands", match=lambda text: len(text.splitlines()) == 37)
    print("ok: native UI, command search, cursor, resize and Ctrl+C")

    t.send("Привет")
    t.wait("Atlas · 1 · Привет", "Context", absent=("esc interrupt",))
    original, = (p.parent for p in (t.home / "sessions").rglob("session.json"))
    t.resize(64, 19)
    t.wait("Atlas · 1 · Привет", "tui_fixture", absent=("Context",),
           match=lambda text: len(text.splitlines()) == 19)
    t.resize(144, 37)
    t.wait("Atlas · 1 · Привет", "Context")
    t.keys("C-x", "b")
    t.wait("Atlas · 1 · Привет", absent=("Context",))
    t.keys("C-x", "b")
    t.wait("Context")
    t.send("снова")
    t.wait("Atlas · 2 · снова", absent=("esc interrupt",))
    t.keys("C-x", "m")
    t.wait("Search models", "Orion")
    t.text("Orion")
    t.wait("Orion tui_fixture")
    t.keys("Enter")
    t.wait("Orion tui_fixture", absent=("Search models", "favorite ctrl+f"))
    t.text("/hell")
    t.wait("/hello", "Greeting")
    t.keys("Tab")
    t.wait("/hello", absent=("Greeting", "Привет мир"))
    t.send("мир")
    t.wait("Orion · 3 · Привет мир", absent=("esc interrupt",))
    t.send("//hello буквально")
    t.wait("Orion · 4 · /hello буквально", absent=("esc interrupt",))
    print("ok: two turns, sidebar, selected model, Core command and escaped slash")

    t.text("/probe")
    t.wait("Command fixture")
    t.keys("Tab")
    t.wait("/probe", absent=("Command fixture",))
    t.keys("Enter")
    t.wait("Permission required", "probe_command", "Reject")
    assert not (t.work / "command-started").exists()
    t.keys("Right", "Enter")
    t.wait("Orion tui_fixture", absent=("Permission required", "esc interrupt"))
    # The client may restore a rejected command to the editor.
    t.keys("C-u")
    t.send("question")
    t.wait("Permission required", "request_user_input", "Allow once")
    t.keys("Enter")
    t.wait("Куда поедем?", "Казань", "Пермь")
    t.keys("Down", "Enter")
    t.wait("Выбрано", "city: Пермь", absent=("esc interrupt",))
    assert not (t.work / "command-started").exists()
    print("ok: explicit rejection, one-time approval and second answer")

    t.send("wait")
    # The model deliberately withholds its terminal response. Do not depend
    # on the 300 ms interval between deltas in the other turns.
    t.wait("esc interrupt", match=lambda text: "Начало потока" in {s.strip() for s in text.splitlines()})
    t.text("лишнее")
    t.keys("C-x", "Enter")
    t.wait("1 queued", "лишнее")
    t.keys("C-x", "q")
    t.wait("Search queued prompts", "delete ctrl+d")
    t.keys("C-d")
    t.wait("esc interrupt", absent=("queued", "лишнее"))
    t.text("продолжение")
    t.keys("C-x", "Enter")
    t.wait("1 queued", "продолжение")
    t.keys("Escape")
    t.wait("esc again to interrupt")
    t.keys("Escape")
    t.wait("1 queued", absent=("esc interrupt", "esc again to interrupt"))
    t.keys("C-x", "q")
    t.wait("Search queued prompts", "undo ctrl+u")
    t.keys("C-u")
    t.cursor_after("продолжение")
    t.keys("Enter")
    completed = t.wait("· продолжение", absent=("esc interrupt", "1 queued"))
    assert completed.count("· продолжение") == 1
    print("ok: streamed prefix, queue/delete, double Esc and one explicit resend")

    t.keys("C-g")
    t.wait("Atlas · 1 · Привет", "Jump to latest")
    t.keys("PageDown")
    t.wait("Jump to latest", absent=("Atlas · 1 · Привет",))
    t.keys("End")
    t.wait("· продолжение", absent=("Jump to latest",))
    t.keys("C-x", "n")
    t.wait("tui_fixture", "ctrl+p commands", absent=("· продолжение",))
    t.send("отдельно")
    t.wait("· 1 · отдельно", absent=("esc interrupt",))
    t.keys("M-Up")
    t.wait("· продолжение", absent=("· 1 · отдельно",))
    t.keys("M-Down")
    t.wait("· 1 · отдельно", absent=("· продолжение",))
    t.exit()
    print("ok: scrolling, new chat, tabs and terminal restoration")
    return original


def exercise_resume(t, original):
    t.start("-c")
    t.wait("· 1 · отдельно", absent=("· продолжение",))
    t.keys("C-x", "l")
    t.wait("Search sessions", "Привет", "отдельно")
    t.text("Привет")
    # The marker distinguishes the selected result from the same title in a background tab.
    # The right border is present on terminals with room for a framed dialog.
    t.wait("Привет", absent=("Search sessions",), match=lambda text: re.search(r"(?m)┃ +Привет *(?:│ *)?$", text))
    t.keys("Enter")
    t.wait("· продолжение", absent=("· 1 · отдельно",))
    t.run("set-buffer", "--", "строка один\nстрока два")
    t.run("paste-buffer", "-p", "-d", "-t", t.pane)
    t.wait("строка один", "строка два", absent=("esc interrupt",))
    t.keys("BSpace", "BSpace", "BSpace")
    t.send("три")
    t.wait("· строка один", "строка три", absent=("esc interrupt",))
    session_id = t.exit_with_id()
    t.start("-s", session_id)
    t.wait("· строка один", "строка три")
    t.exit()
    t.start()
    t.wait("tui_fixture", "ctrl+p commands", absent=("· строка один", "· 1 · отдельно"))
    t.send("/exit")
    t.restored()
    print("ok: continue, session search, bracketed paste, editing and printed session ID")

    t.start(resume=original)
    t.wait("· строка один", "строка три")
    for index in range(26):
        value = f"page-{index:02}"
        t.send(value)
        t.wait(f"· {value}", absent=("esc interrupt",))
    t.exit()
    t.start(resume=original)
    t.wait("· page-25")
    t.keys("C-g")
    t.wait("Atlas · 1 · Привет", "Jump to latest")
    t.keys("End")
    t.wait("· page-25", absent=("Jump to latest",))
    print("ok: explicit directory, cold resume beyond 50 messages, beginning and latest")
    t.send("wait")
    t.wait("esc interrupt", "Начало потока")
    os.kill(int((t.work / "tui.pid").read_text()), signal.SIGTERM)
    t.restored()
    t.start(resume=t.work / "missing")
    assert "Error:" in t.restored(code=1)
    print("ok: SIGTERM during a turn and failed startup both restore stty")


def exercise_cli(t):
    result = subprocess.run(t.command() + ["обычный запуск"], cwd=t.work, env=t.env, check=True,
                            stdout=subprocess.PIPE, text=True, timeout=20)
    assert "· 1 · обычный запуск" in result.stdout and "\x1b" not in result.stdout, result.stdout
    result = subprocess.run(t.command() + ["--interactive"], cwd=t.work, env=t.env, check=True,
                            input="режим REPL\n/exit\n", stdout=subprocess.PIPE, text=True, timeout=20)
    assert "· 1 · режим REPL" in result.stdout and "\x1b" not in result.stdout, result.stdout
    print("ok: ordinary single-run CLI and line REPL")


def exercise_projects(t):
    # A CLI-created session has no pre-existing TUI tab or alias in this project.
    second = t.work.parent / "Второй проект"
    second.mkdir()
    result = subprocess.run(t.command(second) + ["Сигма"], cwd=second, env=t.env, check=True,
                            stdout=subprocess.PIPE, text=True, timeout=20)
    assert "· 1 · Сигма" in result.stdout, result.stdout
    t.start()
    t.wait("tui_fixture", "ctrl+p commands")
    t.keys("C-x", "l")
    t.wait("Search sessions", "all projects ctrl+a")
    t.text("Сигма")
    # Check both the initial filter and the one restored after the foreign
    # session is already in the local catalog.
    for toggle_back in (True, False):
        t.wait("No sessions found", "all projects ctrl+a")
        t.keys("C-a")
        t.wait("current directory ctrl+a", match=lambda text: re.search(r"(?m)┃ +Сигма(?: |$)", text))
        if toggle_back:
            t.keys("C-a")
    t.keys("Enter")
    t.wait("· 1 · Сигма", absent=("current directory ctrl+a",))
    t.text("/probe")
    t.wait("Command fixture")
    t.keys("Tab")
    t.wait("/probe", absent=("Command fixture",))
    t.keys("Enter")
    t.wait("Permission required", "probe_command", second.name)
    t.keys("Enter")
    result = t.wait("tui_fixture", absent=("Permission required", "esc interrupt"),
                    match=lambda _: (second / "command-started").exists())
    assert "Failed to run command" not in result, result
    assert not (t.work / "command-started").exists()
    # A successfully executed slash command must not be restored as a draft
    # and run a second time when the user sends their next message.
    t.text("продолжение Сигмы")
    editor = t.wait("продолжение Сигмы")
    assert re.search(r"(?m)^ *┃ +продолжение Сигмы *$", editor), editor
    t.keys("Enter")
    t.wait("· 2 · продолжение Сигмы", absent=("esc interrupt",))
    session_id = t.exit_with_id()
    t.start("--session", session_id)
    t.wait("· 2 · продолжение Сигмы", second.name)
    t.exit()
    t.start("--continue", project=second)
    t.wait("· 2 · продолжение Сигмы")
    t.exit()
    t.start("--continue")
    t.wait(t.work.name, "Начало потока →", absent=("· 2 · продолжение Сигмы",))
    t.exit()
    print("ok: all-project search, execution in the chosen directory and continue there")


def exercise_delivery(t):
    # While the model is held, ordinary Enter steers the running turn. An
    # explicitly queued prompt must wait for a successful end of turn.
    t.start()
    t.wait("tui_fixture", "ctrl+p commands")
    t.send("wait")
    t.wait("esc interrupt", "Начало потока")
    t.send("сразу")
    # A pending steer is a message above the editor. Its visual marker can
    # be color alone, so do not require a particular label or ANSI palette.
    t.wait("сразу", "esc interrupt", absent=("1 queued",),
           match=lambda text: any("сразу" in line for line in text.splitlines()[:t.cursor()[1]]))
    t.text("отложено")
    t.keys("C-x", "Enter")
    t.wait("1 queued · отложено", "сразу", "esc interrupt")
    t.keys("Escape")
    t.wait("esc again to interrupt")
    t.keys("Escape")
    t.wait("2 queued", absent=("esc interrupt", "esc again to interrupt"))
    t.keys("C-x", "q")
    t.wait("Search queued prompts", "сразу", "отложено")
    t.keys("Escape")
    t.wait("2 queued", absent=("Search queued prompts",))
    t.send("возобновить")
    answers = re.compile(r"(?:Atlas|Orion) · \d+ · (сразу|возобновить|отложено)")
    settled = t.wait("1 queued", "сразу", absent=("esc interrupt",),
                     match=lambda text: len(answers.findall(text)) >= 2)
    assert answers.findall(settled) == ["возобновить", "отложено"], settled
    t.keys("C-x", "q")
    t.wait("Search queued prompts", "сразу")
    t.keys("C-d")
    t.wait("· отложено", absent=("queued",))
    t.exit()
    print("ok: active turn steer and queued follow-up survive cancellation with distinct delivery")


def exercise_effort(root, binary, modules, client):
    # process_model's capture mode records the canonical model request even
    # without attachments, so check what reached the provider, not just the UI.
    capture = root / "requests.jsonl"
    settings = effort_profile(modules)
    settings["module_config"]["model"]["tui_fixture"].update(
        mode="image_probe", capture_path=str(capture), terminal={"kind": "response", "response": {
            "messages": [{"role": "Assistant", "phase": None, "name": None, "tool_call_id": None,
                          "metadata": None, "parts": [{"provenance": "model", "scope": "conversation",
                                                       "payload": {"Text": {"text": "ok"}}}]}],
            "tool_calls": [], "finish_reason": "Stop", "usage": None, "end_turn": True, "provider_metadata": None,
        }})
    t = Terminal(root, binary, settings, client)
    try:
        t.start()
        t.wait("Atlas tui_fixture", "ctrl+p commands")
        t.keys("C-t")
        t.wait("tui_fixture · low")
        t.keys("C-t")
        t.wait("tui_fixture · future")
        t.send("проверка")
        t.wait("Images received: 0", absent=("esc interrupt",))
        t.keys("C-t")
        t.wait("Atlas tui_fixture", absent=("tui_fixture · future",))
        t.send("по умолчанию")
        t.wait(absent=("esc interrupt",), match=lambda text: text.count("Images received: 0") == 2)
        t.exit()
        efforts = [json.loads(r)["reasoning"]["effort"] for r in capture.read_text().splitlines()]
        assert efforts == ["future", None], efforts
        print("ok: selected and reset effort in actual model requests")
    finally:
        t.close()


def run_scenario(root, binary, modules, client=None):
    if not shutil.which("tmux"):
        raise SystemExit("Install tmux to run the PTY test")
    t = Terminal(root / "chat", binary, profile(modules), client)
    try:
        original = exercise_chat(t)
        exercise_resume(t, original)
        exercise_cli(t)
        exercise_projects(t)
        exercise_delivery(t)
    finally:
        t.close()
    exercise_effort(root / "effort", binary, modules, client)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin-dir", type=Path, help="test the delivered bin/ directory, including its own frontend")
    parser.add_argument("--proteus", type=Path, help="standalone Core executable")
    parser.add_argument("--modules", type=Path, help="directory with module executables")
    parser.add_argument("--client", type=Path, help="standalone native client (also PROTEUS_TUI_CLIENT)")
    args = parser.parse_args()
    if not __debug__:
        parser.error("Run this smoke test without -O or PYTHONOPTIMIZE")
    if args.bin_dir:
        if args.proteus or args.modules or args.client:
            parser.error("--bin-dir selects the complete set of binaries")
        modules = args.bin_dir.resolve()
        binary, client = modules / "proteus", None
        required = [binary, modules / "proteus-tui"]
    else:
        if not args.proteus or not args.modules:
            parser.error("pass --bin-dir or both --proteus and --modules")
        binary, modules = args.proteus.resolve(), args.modules.resolve()
        client = args.client or os.environ.get("PROTEUS_TUI_CLIENT")
        client = Path(client).resolve() if client else None
        required = [binary, client or binary.with_name("proteus-tui")]
    for path in required:
        if not path.is_file() or not os.access(path, os.X_OK):
            parser.error(f"missing executable: {path}")
    # A deep TMPDIR can exceed the Unix socket name limit on Linux.
    with tempfile.TemporaryDirectory(prefix="proteus-tui-", dir="/tmp") as tmp:
        run_scenario(Path(tmp).resolve(), binary, modules, client)


if __name__ == "__main__":
    main()
