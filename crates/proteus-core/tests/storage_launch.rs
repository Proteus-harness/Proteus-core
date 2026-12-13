//! Synthetic CLI + two HTTP supervisors, no accounts, models or live profiles.
#![cfg(unix)]

use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::{SocketAddr, TcpStream},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{Barrier, mpsc},
    time::Duration,
};

use proteus_contracts::app_protocol::http::StorageLaunchSnapshot;
use serde_json::{Value, json};

const TIMEOUT: Duration = Duration::from_secs(20);
const TOKEN: &str = "synthetic-storage-launch";
const SETTINGS: &str = "/config/storage-launch";

struct Agent {
    child: Child,
    addr: SocketAddr,
    session: PathBuf,
}

impl Agent {
    fn start(profile: &Path, resume: Option<&Path>) -> Self {
        let root = profile.parent().unwrap();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_proteus"));
        cmd.env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", root)
            .env("PROTEUS_HOME", root.join("home"))
            .env("PROTEUS_CONFIG_HOME", root.join("config"))
            .env("XDG_CACHE_HOME", root.join("cache"))
            .current_dir(root)
            .arg("--config")
            .arg(profile)
            .arg("--cwd")
            .arg(root);
        if let Some(path) = resume {
            cmd.arg("--resume-session").arg(path);
        } else {
            cmd.arg("--new-session");
        }
        let mut agent = Self {
            child: cmd
                .args([
                    "server",
                    "http",
                    "--port",
                    "0",
                    "--token",
                    TOKEN,
                    "--ready-stdout",
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap(),
            addr: SocketAddr::from(([127, 0, 0, 1], 0)),
            session: PathBuf::new(),
        };
        let out = agent.child.stdout.take().unwrap();
        let (tx, rx) = mpsc::sync_channel(1);
        std::thread::spawn(move || {
            for line in BufReader::new(out).lines().map_while(Result::ok) {
                if let Ok(value) = serde_json::from_str::<Value>(&line)
                    && value["type"] == "http_ready"
                {
                    let _ = tx.try_send(value["origin"].as_str().unwrap().to_owned());
                }
            }
        });
        let ready = rx.recv_timeout(TIMEOUT).unwrap();
        agent.addr = ready.strip_prefix("http://").unwrap().parse().unwrap();
        assert_eq!(agent.addr.ip(), std::net::Ipv4Addr::LOCALHOST);
        agent.session =
            serde_json::from_value(agent.get("/bootstrap")["session_dir"].clone()).unwrap();
        assert!(agent.session.starts_with(root));
        agent
    }

    fn request(&self, route: &str, body: Option<Value>) -> (u16, Value) {
        let path = if route.starts_with("/config/") {
            let encoded: String = self
                .session
                .as_os_str()
                .as_encoded_bytes()
                .iter()
                .map(|byte| format!("%{byte:02X}"))
                .collect();
            format!("{route}?session_dir={encoded}")
        } else {
            route.to_owned()
        };
        let mut stream = TcpStream::connect_timeout(&self.addr, TIMEOUT).unwrap();
        stream.set_read_timeout(Some(TIMEOUT)).unwrap();
        stream.set_write_timeout(Some(TIMEOUT)).unwrap();
        let method = if body.is_some() { "POST" } else { "GET" };
        let data = body.map(|v| v.to_string()).unwrap_or_default();
        write!(stream, "{method} {path} HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {TOKEN}\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{data}", self.addr, data.len()).unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).unwrap();
        let (headers, json) = response.split_once("\r\n\r\n").unwrap();
        (
            headers.split_whitespace().nth(1).unwrap().parse().unwrap(),
            serde_json::from_str(json).unwrap(),
        )
    }

    fn get(&self, path: &str) -> Value {
        let (status, result) = self.request(path, None);
        assert_eq!(status, 200, "{path}: {result}");
        result
    }

    fn post(&self, route: &str, body: Value) -> Value {
        let (status, result) = self.request(route, Some(body));
        assert_eq!(status, 200, "{route}: {result}");
        assert_ne!(result["ok"], false, "{route}: {result}");
        result
    }

    fn state(&self, current: bool, next: bool) -> String {
        let state: StorageLaunchSnapshot = serde_json::from_value(self.get(SETTINGS)).unwrap();
        assert_eq!(
            (
                state.current_new_conversations,
                state.next_new_conversations
            ),
            (current, next)
        );
        assert!(!state.stale);
        state.revision
    }

    fn save(&self, revision: &str, enable: bool) -> u16 {
        self.request(
            SETTINGS,
            Some(json!({"expected_revision":revision,"new_conversations":enable})),
        )
        .0
    }

    fn send(&self, dir: &Path, backend: &str, conversation: bool) {
        self.post("/send", json!({"session_dir":dir, "text":"synthetic"}));
        assert_eq!(dir.join(".conversation").is_dir(), conversation);
        assert_eq!(
            dir.join(format!("journal.{backend}")).is_file(),
            !conversation
        );
    }

    fn create(&self, backend: &str, conversation: bool) -> PathBuf {
        let value = self.post("/new-session", json!({}));
        let dir = PathBuf::from(value["output"]["session_dir"].as_str().unwrap());
        assert!(!dir.exists());
        self.send(&dir, backend, conversation);
        dir
    }
}

impl Drop for Agent {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn profile(root: &Path, backend: &str) -> PathBuf {
    let path = root.join("config.json");
    let config = json!({
        "profile":{"name":"synthetic"},
        "active_provider":null, "providers":{},
        "agent_control":{"surface":"none","roles":[]},
        "modules":{"session_storage":backend},
        "components":{"storage":{
            "command": std::env::var("PROTEUS_TEST_SESSION_STORAGE_MODULE").unwrap(),
            "exports":{"session_storage":{"jsonl":{}, "sqlite":{}}}
        }}
    });
    fs::write(&path, serde_json::to_vec(&config).unwrap()).unwrap();
    path
}

#[test]
fn two_agents_cancel_reload_and_reopen_both_owners() {
    for backend in ["jsonl", "sqlite"] {
        let root = tempfile::tempdir().unwrap();
        let path = profile(root.path(), backend);
        // Keep checking both directions when a profile explicitly selects
        // the original backend, independent of the worker's default.
        let mut config: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        config["module_config"] =
            json!({"session_storage":{(backend):{"new_conversations":false}}});
        fs::write(&path, serde_json::to_vec(&config).unwrap()).unwrap();
        let original = fs::read(&path).unwrap();
        let a = Agent::start(&path, None);
        let b = Agent::start(&path, None);
        let ra = a.state(false, false);
        let rb = b.state(false, false);
        let barrier = Barrier::new(2);
        std::thread::scope(|scope| {
            let other = scope.spawn(|| {
                barrier.wait();
                b.save(&rb, true)
            });
            barrier.wait();
            let mut statuses = [a.save(&ra, true), other.join().unwrap()];
            statuses.sort();
            assert_eq!(statuses, [200, 409]);
        });
        assert_eq!(fs::read(&path).unwrap(), original);
        let pending = a.state(false, true);
        assert_eq!(a.save(&pending, true), 200);
        assert_eq!(a.state(false, true), pending);
        assert_eq!(b.save(&b.state(false, true), false), 200);
        assert_eq!(
            a.save(&ra, true),
            409,
            "cancel must not restore an old revision"
        );
        assert_eq!(a.save(&pending, true), 409);
        assert_eq!(a.save(&a.state(false, false), true), 200);
        drop(b);

        // Neither the dedicated endpoint nor a stale hot save can change the binding.
        let revision = a.state(false, true);
        assert_eq!(
            a.request(
                SETTINGS,
                Some(json!({
                    "expected_revision": revision,
                    "new_conversations": false,
                    "modules": {}
                }))
            )
            .0,
            400
        );
        assert_eq!(
            a.request(
                "/config/builder",
                Some(json!({
                    "module_config": {"session_storage": {(backend): {"new_conversations": true}}}
                }))
            )
            .0,
            400
        );
        assert_eq!(fs::read(&path).unwrap(), original);
        a.post("/config/builder", json!({"permission_mode":"plan"}));
        assert_eq!(a.state(false, true), revision);
        a.send(&a.session, backend, false);
        let legacy = a.create(backend, false);
        drop(a);

        let active = Agent::start(&path, Some(&legacy));
        assert_eq!(active.session, legacy);
        let now = active.state(true, true);
        assert_eq!(active.save(&revision, false), 409);
        assert_eq!(active.get("/config/builder")["permission_mode"], "plan");
        active.send(&legacy, backend, false);
        assert_eq!(active.save(&now, false), 200);
        assert_eq!(active.save(&active.state(true, false), true), 200);
        active.post("/config/builder", json!({"permission_mode":"normal"}));
        assert_eq!(active.save(&active.state(true, true), false), 200);
        let native = active.create(backend, true);
        drop(active);

        let reverted = Agent::start(&path, Some(&native));
        reverted.state(false, false);
        reverted.send(&native, backend, true);
        reverted.create(backend, false);
        assert_eq!(reverted.get("/config/builder")["permission_mode"], "normal");
    }
}

#[test]
fn fresh_chats_follow_the_worker_default_and_explicit_rollback_survives_a_restart() {
    for backend in ["jsonl", "sqlite"] {
        let root = tempfile::tempdir().unwrap();
        let path = profile(root.path(), backend);
        let agent = Agent::start(&path, None);
        let revision = agent.state(true, true);
        let native = agent.create(backend, true);
        assert_eq!(agent.save(&revision, false), 200);
        agent.state(true, false);
        drop(agent);
        let old = Agent::start(&path, Some(&native));
        old.send(&native, backend, true);
        let legacy = old.create(backend, false);
        assert_eq!(old.save(&old.state(false, false), true), 200);
        drop(old);
        let restored = Agent::start(&path, Some(&legacy));
        restored.state(true, true);
        restored.send(&legacy, backend, false);
        restored.create(backend, true);
    }
}

#[test]
fn external_storage_changes_are_never_hidden_or_overwritten() {
    let root = tempfile::tempdir().unwrap();
    let path = profile(root.path(), "jsonl");
    let agent = Agent::start(&path, None);
    let initial = agent.state(true, true);
    agent.create("jsonl", true);
    assert_eq!(agent.save(&initial, false), 200);
    let pending = agent.state(true, false);
    // Changing the source invalidates a previously saved preference.
    let mut replaced: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    replaced["module_config"] = json!({"session_storage":{"jsonl":{"new_conversations":false}}});
    let changed = serde_json::to_vec(&replaced).unwrap();
    fs::write(&path, &changed).unwrap();
    assert_eq!(agent.save(&pending, false), 400);
    assert_eq!(
        agent.request("/new-session", Some(json!({}))).1["ok"],
        false
    );
    assert_eq!(fs::read(&path).unwrap(), changed);
    drop(agent);
    let restarted = Agent::start(&path, None);
    let ignored = restarted.get(SETTINGS);
    assert_eq!(ignored["stale"], true);
    assert_eq!(ignored["next_new_conversations"], false);
    restarted.create("jsonl", false);
    assert_eq!(
        restarted.save(ignored["revision"].as_str().unwrap(), false),
        200
    );
    restarted.state(false, false);
    assert_eq!(fs::read(&path).unwrap(), changed);
}

#[test]
fn directory_profile_preserves_explicit_opt_in_and_rejects_damaged_preferences() {
    let root = tempfile::tempdir().unwrap();
    let source = profile(root.path(), "sqlite");
    let mut config: Value = serde_json::from_slice(&fs::read(&source).unwrap()).unwrap();
    config.as_object_mut().unwrap().remove("active_provider");
    config["module_config"] = json!({"session_storage":{"sqlite":{"new_conversations":true}}});
    let directory = root.path().join("configs");
    fs::create_dir(&directory).unwrap();
    let path = directory.join("agent.toml");
    let original = toml::to_string(&config).unwrap();
    fs::write(&path, &original).unwrap();
    let enabled = Agent::start(&directory, None);
    assert_eq!(enabled.save(&enabled.state(true, true), false), 200);
    enabled.post("/config/builder", json!({"permission_mode":"plan"}));
    enabled.state(true, false);
    enabled.create("sqlite", true);
    drop(enabled);
    let ordinary = Agent::start(&directory, None);
    ordinary.state(false, false);
    let legacy = ordinary.create("sqlite", false);
    let revision = ordinary.state(false, false);
    let marker = directory.join(".proteus-storage-launch");
    fs::write(&marker, b"{").unwrap();
    assert_eq!(ordinary.save(&revision, true), 400);
    assert_eq!(fs::read(&marker).unwrap(), b"{");
    drop(ordinary);
    let recovery = Agent::start(&directory, Some(&legacy));
    assert_eq!(recovery.request(SETTINGS, None).0, 400);
    recovery.send(&legacy, "sqlite", false);
    recovery.create("sqlite", true);
    assert_eq!(fs::read_to_string(&path).unwrap(), original);
}
