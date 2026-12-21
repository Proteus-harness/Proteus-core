#!/usr/bin/env python3
"""Standalone PTY smoke of the native OpenCode 2.5.1 launcher. No Core or provider."""
import argparse
import base64
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import shlex
import shutil
import signal
import subprocess
import tempfile
import threading
import time
from urllib.parse import parse_qs, urlsplit

ROOT = Path(__file__).resolve().parents[2]
PASSWORD = "synthetic-proteus-ui-password"
AUTH = "Basic " + base64.b64encode(f"opencode:{PASSWORD}".encode()).decode()
SESSION = "ses_00000000000000000000000000"

# Build just the actual command constructor, independent of the adapter. The
# test executable replaces itself with the client and never prints its env.
RUST = r'''
#[path = SOURCE]
mod frontend;

fn main() -> anyhow::Result<()> {
    use std::os::unix::process::CommandExt;
    let addr = std::env::var("FIXTURE_ADDR")?.parse()?;
    let password = "synthetic-proteus-ui-password";
    let cwd = std::env::current_dir()?;
    let id = std::env::args().nth(1);
    assert!(frontend::command("127.0.0.1:0".parse()?, password, &cwd, None).is_err());
    assert!(frontend::command("192.0.2.1:4242".parse()?, password, &cwd, None).is_err());
    assert!(frontend::command(addr, "", &cwd, None).is_err());
    assert!(frontend::command(addr, password, &cwd, Some("--auto")).is_err());
    if std::env::var_os("EXPECT_NO_CLIENT").is_some() {
        assert!(frontend::command(addr, password, &cwd, None).is_err());
        return Ok(());
    }
    let mut cmd = frontend::command(addr, password, &cwd, id.as_deref())?;
    if let Some(expected) = std::env::var_os("EXPECT_CLIENT") {
        assert_eq!(cmd.get_program(), expected);
        return Ok(());
    }
    assert!(cmd.get_args().any(|arg| arg == "--no-plugins"));
    assert!(cmd.get_args().all(|a| !a.to_string_lossy().contains(password)));
    assert!(cmd.get_current_dir().is_some_and(|p| p != cwd));
    for forbidden in ["AMBIENT_TEST_VARIABLE", "OPENCODE_SERVER_PASSWORD", "PROTEUS_TUI_CLIENT"] {
        assert!(cmd.get_envs().all(|(key, _)| key != forbidden));
    }
    assert!(cmd.get_envs().any(|(key, v)| key == "OPENCODE_PASSWORD" && v == Some(password.as_ref())));
    Err(cmd.exec().into())
}
'''


def runner(root):
    source = ROOT / "crates/proteus-tui/src/frontend.rs"
    manifest = root / "runner"
    manifest.mkdir()
    (manifest / "Cargo.toml").write_text("""
[workspace]
[package]
name = "frontend-smoke"
edition = "2024"
version = "0.0.0"
[dependencies]
anyhow = "1"
[profile.dev]
debug = 0
incremental = false
""")
    (manifest / "src").mkdir()
    (manifest / "src/main.rs").write_text(RUST.replace("SOURCE", json.dumps(str(source), ensure_ascii=False)))
    subprocess.run(["cargo", "build", "--offline", "--quiet", "-j1", "--target-dir", str(manifest / "target")],
                   cwd=manifest, check=True, timeout=120)
    return manifest / "target/debug/frontend-smoke"


def handler(project, auth_failures, requests):
    location = {"directory": str(project)}
    model = {"id": "atlas", "providerID": "fixture"}
    now = int(time.time() * 1000)
    chat = {"id": SESSION, "title": "Fixture conversation", "location": location, "projectID": "test",
            "agent": "build", "model": model, "cost": 0, "time": {"created": now, "updated": now},
            "tokens": {"input": 0, "output": 0, "reasoning": 0, "cache": {"read": 0, "write": 0}}}
    directory = {"id": "test", **location, "canonical": str(project)}
    catalog = {
        "/api/agent": [{"id": "build", "name": "Build", "mode": "primary", "description": "Fixture",
                        "hidden": False, "request": {"settings": {}, "headers": {}, "body": {}},
                        "permissions": []}],
        "/api/provider": [{"id": "fixture", "name": "Proteus", "settings": {},
                           "activation": "enabled", "package": "fixture"}],
        "/api/model": [{**model, "modelID": "atlas", "name": "Atlas", "settings": {}, "enabled": True,
                        "package": "fixture", "status": "active", "variants": [], "cost": [],
                        "capabilities": {"tools": True, "input": ["text"], "output": ["text"]},
                        "time": {"released": now}, "limit": {"context": 8192, "output": 1024}}],
        "/api/vcs": {"branch": {}},
        "/api/mcp/resource": {"resources": [], "templates": []},
        "/api/experimental/flag": {},
    }

    class Handler(BaseHTTPRequestHandler):
        def handle(self):
            # Ctrl+C and SIGTERM close in-flight reads along with the event
            # stream, sometimes before the HTTP reply has been flushed.
            try:
                super().handle()
            except (BrokenPipeError, ConnectionResetError):
                pass

        def log_message(self, *_):
            pass

        def do_GET(self):
            url = urlsplit(self.path)
            path = url.path
            if self.headers.get("Authorization") != AUTH:
                auth_failures.append(path)
                self.send_error(401)
                return
            requests.append((path, parse_qs(url.query)))
            if path == "/api/event":
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.end_headers()
                event = {"type": "server.connected", "id": "evt_00000000000000000000000000",
                         "created": now, "data": {"stream": "fixture"}}
                self.wfile.write(("data: " + json.dumps(event) + "\n\n").encode())
                self.wfile.flush()
                self.connection.settimeout(40)
                try:
                    self.connection.recv(1)
                except OSError:
                    pass
                return
            if path == "/api/info":
                data = {"version": "2.5.1", "pid": os.getpid(), "hostname": "localhost", "urls": [],
                        "paths": {"tmp": str(project.parent)}, "capabilities": {"persistentPty": False}}
            elif path == "/api/project":
                data = [{**directory, "time": {"created": now, "updated": now, "active": now}, "sandboxes": []}]
            elif path == "/api/location":
                data = {**location, "project": directory}
            elif path == "/api/config":
                data = []
            elif path == "/api/session/active":
                data = {"data": {}}
            elif path == f"/api/session/{SESSION}":
                data = {"data": chat}
            elif path == "/api/session" or path.endswith("/message"):
                data = {"data": [], "cursor": {"next": None, "previous": None}}
            elif path.startswith("/api/session/"):
                data = {"data": []}
            elif path == "/api/experimental/migration/v1":
                data = {"status": "completed"}
            else:
                data = {"location": location, "data": catalog.get(path, [])}
            body = json.dumps(data).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def do_POST(self):
            if self.headers.get("Authorization") != AUTH:
                auth_failures.append(urlsplit(self.path).path)
                self.send_error(401)
                return
            self.send_response(204)
            self.end_headers()

    return Handler


def discovery(root, binary):
    # No shim is ever executed, including the non-native name opencode.
    system = root / "system"
    system.mkdir()
    env = {"HOME": str(root), "PATH": f".:{system}", "FIXTURE_ADDR": "127.0.0.1:4242"}

    def candidate(path):
        path.write_text("do not run")
        path.chmod(0o700)
        return str(path)

    def probe(**extra):
        subprocess.run([str(binary)], cwd=root, env=env | extra, check=True, timeout=5)

    candidate(system / "opencode")
    candidate(root / "proteus-tui")
    probe(EXPECT_NO_CLIENT="1")
    native = candidate(system / "opencode-native")
    probe(EXPECT_CLIENT=native)
    bundled = candidate(binary.parent / "proteus-tui")
    probe(EXPECT_CLIENT=bundled)
    probe(EXPECT_CLIENT=native, PROTEUS_TUI_CLIENT=native)
    probe(EXPECT_NO_CLIENT="1", PROTEUS_TUI_CLIENT=str(root / "absent"))
    print("ok: override, packaged client, PATH and no implicit TypeScript or current-directory fallback")


def smoke(root, binary, frontend):
    project = root / "isolated project"
    project.mkdir()
    (project / ".git").mkdir()
    # The app must use the isolated state even when the calling environment
    # explicitly names another OpenCode configuration directory.
    state = project / "state"
    plugins = project / ".opencode/plugins/fixture"
    plugins.mkdir(parents=True)
    (project / ".opencode/cli.json").write_text('{"tabs":{"enabled":false}}')
    home = root / "home"
    home.mkdir()
    tmux = [shutil.which("tmux"), "-f", "/dev/null", "-S", str(root / "tmux.sock")]
    failures, requests = [], []
    with ThreadingHTTPServer(("127.0.0.1", 0), handler(project, failures, requests)) as server:
        threading.Thread(target=server.serve_forever, daemon=True).start()
        env = {"HOME": str(home), "PATH": os.defpath, "LANG": "C.UTF-8", "TERM": "xterm-256color",
               "COLORTERM": "truecolor", "SHELL": "/bin/sh", "PROTEUS_TUI_CLIENT": str(frontend),
               "AMBIENT_TEST_VARIABLE": "unused", "OPENCODE_SERVER_PASSWORD": "wrong-ambient-value",
               "OPENCODE_CONFIG_DIR": str(project / ".opencode"), "XDG_STATE_HOME": str(state),
               "FIXTURE_ADDR": f"127.0.0.1:{server.server_port}"}

        def call(*args, check=True):
            return subprocess.run(tmux + list(args), cwd=project, env=env, timeout=5, check=check,
                                  text=True, stdout=subprocess.PIPE).stdout

        def wait(*parts):
            stop = time.monotonic() + 15
            while time.monotonic() < stop:
                screen = call("capture-pane", "-p", "-t", "test:0.0")
                assert PASSWORD not in screen and AUTH not in screen
                assert not failures, failures
                if all(part in screen for part in parts):
                    return
                time.sleep(0.04)
            raise AssertionError(f"Expected {parts!r} in:\n{screen}")

        def wrapped(*args):
            client = shlex.join(["/bin/sh", "-c", 'echo $$ > native.pid; exec "$@"',
                                 "native", str(binary), *args])
            return (f'before=$(stty -g); {client}; status=$?; '
                    'test "$(stty -g)" = "$before" || exit 90; echo "tty-restored-$status"; read stop')

        try:
            call("new-session", "-d", "-s", "test", "-x", "96", "-y", "27", wrapped())
            wait("Atlas", "ctrl+p", "isolated project")
            call("send-keys", "-t", "test:0.0", "C-p")
            wait("Search commands")
            call("send-keys", "-t", "test:0.0", "Escape")
            wait("Atlas", "ctrl+p")
            call("send-keys", "-t", "test:0.0", "C-c")
            wait("tty-restored-0")
            print("ok: real 2.5.1 PTY, authenticated HTTP/SSE, palette, Ctrl+C and tty restore")
            call("respawn-pane", "-k", "-t", "test:0.0", wrapped(SESSION))
            wait("Fixture conversation", "Atlas", "ctrl+p")
            call("send-keys", "-t", "test:0.0", "C-c")
            wait("tty-restored-0")
            call("respawn-pane", "-k", "-t", "test:0.0", wrapped())
            wait("Atlas", "ctrl+p")
            os.kill(int((project / "native.pid").read_text()), signal.SIGTERM)
            wait("tty-restored-0")
            print("ok: SIGTERM restores the terminal")
            assert not failures
            assert sum(path == "/api/event" for path, _ in requests) >= 3
            dirs = [q["location[directory]"][0] for path, q in requests if path == "/api/fs/list"]
            assert len(dirs) >= 2 and len(set(dirs)) == 1 and Path(dirs[0]).parent.parent == state / "Proteus-harness/tui"
            assert Path(dirs[0]) != project
            assert any(path == f"/api/session/{SESSION}" for path, _ in requests)
            assert any(state.rglob("tabs.json"))
            for file in state.rglob("*"):
                if file.is_file():
                    body = file.read_bytes()
                    assert PASSWORD.encode() not in body and AUTH.encode() not in body, file.name
            print("ok: explicit session, persistent isolated tabs and no adapter password in UI files")
        finally:
            call("kill-server", check=False)
            server.shutdown()


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--client", type=Path, required=True)
    args = parser.parse_args()
    if not __debug__:
        parser.error("Run this smoke test without -O or PYTHONOPTIMIZE")
    if not shutil.which("tmux"):
        raise SystemExit("Install tmux to run the PTY smoke")
    with tempfile.TemporaryDirectory(prefix="proteus-frontend-") as tmp:
        root = Path(tmp).resolve()
        binary = runner(root)
        discovery(root, binary)
        smoke(root, binary, args.client.resolve())
