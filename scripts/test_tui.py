#!/usr/bin/env python3
"""Real terminal and Core test, isolated from the user's tmux and profiles."""
import argparse
import json
import os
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
                    "session_storage": "jsonl", "policy": "probe.policy"},
        "permissions": {"mode": "normal"},
        "tools": {"enabled": ["request_user_input", "probe_command"]},
        "commands": {"hello": {"description": "Greeting", "prompt": "Привет $ARGUMENTS"}},
        "components": {
            "storage": component("session-storage", "session_storage", "jsonl"),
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


def run_scenario(root, binary, modules):
    workspace = root / "Проект + &"
    workspace.mkdir()
    home = root / "home"
    config = home / "configs" / "fixture.json"
    config.parent.mkdir(parents=True)
    config.write_text(json.dumps(profile(modules)))
    env = {"HOME": str(home), "LANG": "C.UTF-8", "TERM": "xterm-256color", "PATH": os.defpath,
           "SHELL": "/bin/sh", "XDG_CONFIG_HOME": str(home / ".config")}
    command = [str(binary), "--config", str(config), "--cwd", str(workspace)]
    executable = shutil.which("tmux")
    if not executable:
        raise SystemExit("Install tmux to run the PTY test")
    tmux = [executable, "-f", "/dev/null", "-S", str(root / "tmux.sock")]

    def run(*args, check=True):
        return subprocess.run(tmux + list(args), cwd=workspace, env=env, text=True, check=check,
                              stdout=subprocess.PIPE, timeout=5).stdout

    def screen():
        return run("capture-pane", "-p", "-t", "test:0.0")

    def wait_for(*expected, absent=(), timeout=15):
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            text = screen()
            if all(part in text for part in expected) and not any(part in text for part in absent):
                return text
            time.sleep(0.025)
        raise AssertionError(f"Expected {expected!r} without {absent!r}:\n{text}")

    def keys(*names):
        run("send-keys", "-t", "test:0.0", *names)

    def message(text):
        run("send-keys", "-t", "test:0.0", "-l", text)
        keys("Enter")

    def check_cursor(suffix):
        # These samples use single-cell Cyrillic/ASCII glyphs. Check the real
        # PTY cursor as well as the screen after a resize or a menu closes.
        lines = wait_for(suffix).splitlines()
        row = next(i for i, line in enumerate(lines) if suffix in line)
        column = lines[row].index(suffix) + len(suffix)
        cursor = run("display-message", "-p", "-t", "test:0.0", "#{cursor_x} #{cursor_y} #{cursor_flag}")
        assert cursor.strip() == f"{column} {row} 1", (cursor, column, row, lines)

    def wrapper(*options):
        child = shlex.join(["sh", "-c", 'echo $$ > tui.pid; exec "$@"', "tui", *command, *options, "tui"])
        return (
            f"before=$(stty -g); {child}; status=$?; "
            'test "$(stty -g)" = "$before" || exit 90; echo "tty-restored-$status"; read stop'
        )

    try:
        run("new-session", "-d", "-s", "test", "-x", "92", "-y", "26", wrapper())
        wait_for("Новый чат", "Atlas")
        print("ok: startup")
        keys("C-p")
        wait_for("Команды", "/hello", "/sessions", "Ctrl+R")
        run("send-keys", "-l", "ctrl+o")
        wait_for("Команды · 1", "/sessions", absent=("/hello",))
        keys("Escape")
        wait_for("Сообщение", absent=("/sessions",))
        run("send-keys", "-l", "курсор")
        check_cursor("› курсор")
        run("resize-window", "-x", "32", "-y", "10")
        wait_for("F1 помощь", "курсор")
        check_cursor("› курсор")
        keys("C-c")
        wait_for("Сообщение", absent=("курсор",))
        run("resize-window", "-x", "92", "-y", "26")
        wait_for("Ctrl+O")
        print("ok: shortcut search, Ctrl+C and cursor after resize")
        message("Привет")
        wait_for("Начало потока", "печатает")
        wait_for("Atlas · 1 · Привет", "Сообщение")
        message("снова")
        wait_for("Atlas · 2 · снова", "Сообщение")
        print("ok: streaming and two turns")
        original = next((home / "sessions").rglob("journal.jsonl")).parent
        run("resize-window", "-x", "36", "-y", "11")
        wait_for("Сообщение", "F1 помощь")
        keys("F1")
        wait_for("Справка")
        keys("PageDown", "Escape")
        run("resize-window", "-x", "106", "-y", "32")
        wait_for("Сообщение", "Atlas")
        print("ok: resize and help")
        keys("C-l")
        wait_for("Модель · 2", "Orion")
        keys("o", "r", "i")
        wait_for("Модель · 1", "Orion")
        keys("Enter")
        wait_for("tui_fixture/Orion", "Сообщение")
        keys("C-r")
        wait_for("нет выбора уровня рассуждения")
        keys("Escape")
        run("send-keys", "-l", "/hell")
        wait_for("Сообщение", "/hello", "Greeting")
        keys("Tab")
        wait_for("Команды · 1", "/hello", "вставить")
        keys("Enter")
        wait_for("› /hello", "Сообщение", absent=("Greeting", "Черновик"))
        message("мир")
        wait_for("Orion · 3 · Привет мир", "Сообщение")
        run("send-keys", "-l", "/cle")
        wait_for("/clear", "Очистить историю")
        keys("Enter")
        wait_for("› /clear", "Привет мир", absent=("Очистить историю",))
        keys("C-c")
        wait_for("Привет мир", absent=("/clear",))
        print("ok: model routing, inline and full palettes, server command review")
        message("/probe")
        wait_for("Разрешение", "probe_command", "Отклонить")
        keys("Enter")
        wait_for("Сообщение", absent=("Разрешение",))
        assert not (workspace / "command-started").exists()
        print("ok: approval denied by default")
        message("question")
        wait_for("Разрешение", "request_user_input")
        keys("Right", "Enter")
        wait_for("Вопрос 1 / 1", "Куда поедем?", "Казань", "Пермь")
        keys("Down", "Enter")
        wait_for("Выбрано", "Пермь", "Сообщение")
        wait_for("Вопрос", "Куда поедем?", absent=("Казань",))
        keys("F2")
        wait_for("Вызовы инструментов", "Куда поедем?")
        run("send-keys", "-l", "куда")
        wait_for("Вызовы инструментов · 1", "request_user_input")
        keys("Enter")
        wait_for("Вызов инструмента", "Результат", "Казань", "Пермь")
        keys("Escape")
        wait_for("Вызовы инструментов · 1", "куда")
        keys("Escape")
        wait_for("Сообщение", absent=("Вызовы инструментов",))
        keys("C-t")
        wait_for("Казань", "Результат", "свернуть")
        keys("C-t")
        wait_for("Куда поедем?", "Сообщение", absent=("Казань",))
        print("ok: explicit approval and question, single call and all details")
        message("wait")
        wait_for("печатает", "Черновик")
        run("send-keys", "-l", "старый текст")
        keys("C-s")
        wait_for("Очередь · 1", "старый текст", absent=("Обновляю очередь",))
        keys("C-y")
        wait_for("Очередь 1 / 1", "старый текст")
        keys("C-u")
        message("продолжение")
        wait_for("Очередь · 1", "продолжение", absent=("старый текст",))
        run("send-keys", "-l", "лишнее")
        keys("C-s")
        wait_for("Очередь · 2", absent=("Обновляю очередь",))
        keys("C-y", "PageDown")
        wait_for("Очередь 2 / 2", "лишнее")
        keys("C-d")
        wait_for("Удалить?")
        keys("Enter")
        wait_for("Очередь · 1", "продолжение", absent=("лишнее",))
        keys("C-c")
        wait_for("Черновики · 1", "Сообщение", absent=("печатает", "Выполнение"))
        keys("C-y")
        wait_for("Черновик 1 / 1", "продолжение")
        keys("C-s")
        completed = wait_for("· продолжение", "Сообщение", absent=("Черновики",))
        assert completed.count("· продолжение") == 1
        print("ok: queue edit/delete, cancellation and one explicit resend")
        run("send-keys", "-l", "исходный черновик")
        keys("C-n")
        wait_for("Новый чат", "Сообщение", absent=("исходный черновик", "продолжение"))
        message("отдельно")
        wait_for("· 1 · отдельно", "Сообщение")
        keys("C-o")
        wait_for("Чаты проекта", "Привет", "черновик", "сообщ.")
        run("send-keys", "-l", "привет")
        wait_for("Чаты проекта · 1")
        keys("Enter")
        wait_for("· продолжение", "исходный черновик", "Сообщение", absent=("отдельно",))
        print("ok: new session, picker and per-chat drafts")
        keys("C-q")
        wait_for("tty-restored-0", absent=("Сообщение",))
        print("ok: original terminal restored")
        run("respawn-pane", "-k", "-t", "test:0.0", wrapper("--resume-session", str(original)))
        wait_for("· продолжение", "Сообщение", absent=("исходный черновик",))
        keys("C-p")
        wait_for("Команды", "/model", "/hello")
        keys("Escape")
        wait_for("Сообщение")
        run("set-buffer", "--", "строка один\nстрока два")
        run("paste-buffer", "-p", "-d", "-t", "test:0.0")
        wait_for("› строка один", "строка два", absent=("Черновик",))
        keys("BSpace", "BSpace", "BSpace")
        message("три")
        wait_for("· строка один", "строка три", "Сообщение")
        print("ok: cold resume, commands, bracketed paste and editing")
        # The initial server window covers 50 display rows. A cold reopen
        # must fetch the archived prefix via the exact named revision.
        for index in range(26):
            message(f"page-{index:02}")
            wait_for(f"· page-{index:02}", "Сообщение")
        keys("C-q")
        wait_for("tty-restored-0")
        run("respawn-pane", "-k", "-t", "test:0.0", wrapper("--resume-session", str(original)))
        wait_for("· page-25", "Сообщение")
        keys("C-Home")
        wait_for("Загрузить ранее", absent=("Atlas · 1 · Привет",))
        keys("PageUp")
        wait_for("page-00", absent=("Загрузить ранее",))
        keys("C-Home")
        wait_for("Atlas · 1 · Привет", absent=("Загрузить ранее",))
        keys("C-End")
        wait_for("· page-25")
        print("ok: archived history and return to the live tail")
        message("wait")
        wait_for("печатает", "Черновик")
        os.kill(int((workspace / "tui.pid").read_text()), signal.SIGTERM)
        wait_for("tty-restored-0", absent=("Сообщение",))
        print("ok: SIGTERM during an active turn restores the original terminal")
        run("respawn-pane", "-k", "-t", "test:0.0", wrapper("--resume-session", str(root / "missing")))
        wait_for("tty-restored-1", "Error:", absent=("Запускаю Core",))
        print("ok: startup failure restores the original terminal")
        result = subprocess.run(command + ["обычный запуск"], cwd=workspace, env=env, check=True,
                                stdout=subprocess.PIPE, text=True, timeout=20)
        assert "· 1 · обычный запуск" in result.stdout and "\x1b" not in result.stdout, result.stdout
        result = subprocess.run(command + ["--interactive"], cwd=workspace, env=env, check=True,
                                input="режим REPL\n/exit\n", stdout=subprocess.PIPE, text=True, timeout=20)
        assert "· 1 · режим REPL" in result.stdout and "\x1b" not in result.stdout, result.stdout
        print("ok: ordinary single-run CLI and line REPL")
        config.write_text(json.dumps(effort_profile(modules)))
        run("respawn-pane", "-k", "-t", "test:0.0", wrapper())
        wait_for("Новый чат", "Atlas")
        keys("C-r")
        wait_for("Уровень рассуждения · 3", "future", "low", "Default")
        keys("End", "Enter")
        wait_for(" · future", "Сообщение")
        message("/settings")
        wait_for("Настройки сессии", "Уровень рассуждения", "future")
        run("send-keys", "-l", "reasoning_effort")
        wait_for("Настройки сессии · 1")
        keys("Enter")
        wait_for("Уровень рассуждения · 3", "● future")
        keys("Home", "Enter")
        wait_for("Сообщение", absent=("future",))
        keys("C-q")
        wait_for("tty-restored-0")
        print("ok: session reasoning choices and provider default through Core")
    finally:
        run("kill-server", check=False)


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--proteus", type=Path, required=True)
    parser.add_argument("--modules", type=Path, required=True)
    cli = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="proteus-tui-") as tmp:
        run_scenario(Path(tmp).resolve(), cli.proteus.resolve(), cli.modules.resolve())
