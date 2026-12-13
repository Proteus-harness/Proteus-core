//! Synthetic CLI + two HTTP supervisors, no accounts, models or live profiles.
#![cfg(unix)]

use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::{SocketAddr, TcpStream},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::mpsc,
    time::Duration,
};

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

    fn send(&self, dir: &Path) {
        self.post("/send", json!({"session_dir":dir, "text":"synthetic"}));
        assert!(
            dir.join(".conversation/prepared-conversation.json")
                .is_file()
        );
        assert!(!dir.join("journal.jsonl").exists());
        assert!(!dir.join("journal.sqlite").exists());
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
            "exports":{"session_storage":{"conversation":{}}}
        }}
    });
    fs::write(&path, serde_json::to_vec(&config).unwrap()).unwrap();
    path
}

#[test]
fn new_and_resumed_chats_share_one_owner_and_ignore_retired_preferences() {
    let root = tempfile::tempdir().unwrap();
    let path = profile(root.path(), "conversation");
    let hint = root.path().join(".config.json.proteus-storage-launch");
    fs::write(&hint, b"obsolete setting").unwrap();
    let agent = Agent::start(&path, None);
    assert_eq!(agent.request(SETTINGS, None).0, 404);
    assert_eq!(agent.request(SETTINGS, Some(json!({}))).0, 404);
    agent.send(&agent.session);
    let dir = agent.session.clone();
    let session = fs::read(dir.join("session.json")).unwrap();
    drop(agent);
    let resumed = Agent::start(&path, Some(&dir));
    assert_eq!(resumed.session, dir);
    resumed.send(&dir);
    assert_eq!(fs::read(dir.join("session.json")).unwrap(), session);
    assert_eq!(fs::read(&hint).unwrap(), b"obsolete setting");
}
