#![cfg(unix)]

#[path = "support/model.rs"]
mod test_model;

use std::{
    collections::BTreeMap,
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::{IpAddr, SocketAddr, TcpStream},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{Barrier, mpsc},
    time::Duration,
};

use serde_json::{Value, json};

const HTTP_TIMEOUT: Duration = Duration::from_secs(15);
const TOKEN: &str = "synthetic-operation-test-token";

struct Server {
    child: Child,
    address: SocketAddr,
}

impl Server {
    fn start(config: &Path, workspace: &Path) -> Self {
        Self::start_selected(config, workspace, true)
    }

    fn operations(config: &Path, workspace: &Path) -> Self {
        Self::start_selected(config, workspace, false)
    }

    fn start_selected(config: &Path, workspace: &Path, fresh: bool) -> Self {
        let child = Command::new(env!("CARGO_BIN_EXE_proteus"))
            .current_dir(workspace)
            .arg("--config")
            .arg(config)
            .arg("--cwd")
            .arg(workspace)
            .args(fresh.then_some("--new-session"))
            .args([
                "server",
                "http",
                "--port",
                "0",
                "--token",
                TOKEN,
                "--ready-stdout",
            ])
            .stdout(Stdio::piped())
            .spawn()
            .expect("start the Core CLI");
        let mut server = Self {
            child,
            address: SocketAddr::from(([127, 0, 0, 1], 0)),
        };
        let output = server.child.stdout.take().unwrap();
        let (ready, address) = mpsc::sync_channel(1);
        std::thread::spawn(move || {
            let mut ready = Some(ready);
            for line in BufReader::new(output).lines().map_while(Result::ok) {
                if let Ok(value) = serde_json::from_str::<Value>(&line)
                    && value["type"] == "http_ready"
                    && let Some(send) = ready.take()
                {
                    send.send(value["origin"].as_str().unwrap().to_owned()).ok();
                }
            }
        });
        let origin = address
            .recv_timeout(HTTP_TIMEOUT)
            .expect("HTTP listener ready");
        server.address = origin.strip_prefix("http://").unwrap().parse().unwrap();
        assert_eq!(server.address.ip(), IpAddr::from([127, 0, 0, 1]));
        server
    }

    fn request(&self, method: &str, path: &str, body: Option<Value>) -> (u16, Value) {
        let body = body.map_or_else(String::new, |value| value.to_string());
        let mut stream = TcpStream::connect_timeout(&self.address, HTTP_TIMEOUT).unwrap();
        stream.set_read_timeout(Some(HTTP_TIMEOUT)).unwrap();
        stream.set_write_timeout(Some(HTTP_TIMEOUT)).unwrap();
        write!(
            stream,
            "{method} {path} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\nAuthorization: Bearer {TOKEN}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            self.address,
            body.len(),
        )
        .unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).unwrap();
        let (headers, json) = response.split_once("\r\n\r\n").unwrap();
        let status = headers.split_whitespace().nth(1).unwrap().parse().unwrap();
        (status, serde_json::from_str(json).unwrap())
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn submit(server: &Server, submission: uuid::Uuid, values: &[i32]) -> (u16, Value) {
    server.request(
        "POST",
        "/executions/aggregate",
        Some(json!({"submission_id": submission, "values": values})),
    )
}

fn store_bytes(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut files = BTreeMap::new();
    let mut dirs = vec![root.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                dirs.push(path);
            } else {
                files.insert(
                    path.strip_prefix(root).unwrap().to_path_buf(),
                    fs::read(path).unwrap(),
                );
            }
        }
    }
    files
}

#[test]
#[ignore = "requires a private record-store worker in PROTEUS_TEST_PRIVATE_RECORD_STORE_MODULE"]
fn distinct_operations_survive_core_restart_without_creating_chat_history() {
    let store_worker = std::env::var_os("PROTEUS_TEST_PRIVATE_RECORD_STORE_MODULE")
        .expect("provide a private record-store worker for the HTTP process test");
    let store_worker = fs::canonicalize(store_worker).expect("resolve the storage worker");
    for storage in ["jsonl", "sqlite"] {
        let workspace = tempfile::tempdir().unwrap();
        let profile = workspace.path().join("config.json");
        let operation_root = workspace.path().join("executions");
        let mut config = serde_json::to_value(test_model::config()).unwrap();
        config["app_server"]["standalone_operations"] = json!({
            "root": operation_root,
            "store_worker": store_worker,
            "storage": storage,
        });
        fs::write(&profile, serde_json::to_vec(&config).unwrap()).unwrap();

        let first_submission = uuid::Uuid::new_v4();
        let second_submission = uuid::Uuid::new_v4();
        let server = Server::start(&profile, workspace.path());
        let barrier = Barrier::new(2);
        let (status, first) = std::thread::scope(|scope| {
            let submit_first = || {
                barrier.wait();
                submit(&server, first_submission, &[1, -5, 8])
            };
            let concurrent = scope.spawn(submit_first);
            let first = submit_first();
            assert_eq!(concurrent.join().unwrap(), first);
            first
        });
        assert_eq!(status, 200, "{first}");
        assert_eq!(first["state"], "completed");
        assert_eq!(
            first["result"],
            json!({"count": 3, "sum": 4, "min": -5, "max": 8})
        );
        let (status, second) = submit(&server, second_submission, &[8, 9]);
        assert_eq!(status, 200, "{second}");
        assert_ne!(first["execution_id"], second["execution_id"]);
        assert_eq!(
            second["result"],
            json!({"count": 2, "sum": 17, "min": 8, "max": 9})
        );
        assert_eq!(server.request("GET", "/sessions", None), (200, json!([])));
        drop(server);
        let before_get = store_bytes(&operation_root);
        assert!(!before_get.is_empty());

        let server = Server::start(&profile, workspace.path());
        let path = format!("/executions/{}", first["execution_id"].as_str().unwrap());
        assert_eq!(server.request("GET", &path, None), (200, first.clone()));
        let absent = format!("/executions/{}", uuid::Uuid::new_v4());
        assert_eq!(server.request("GET", &absent, None).0, 404);
        drop(server);
        let after_get = store_bytes(&operation_root);
        assert_eq!(
            before_get.keys().collect::<Vec<_>>(),
            after_get.keys().collect::<Vec<_>>()
        );
        for (path, bytes) in before_get {
            assert!(
                bytes == after_get[&path],
                "GET changed {storage} file {path:?}"
            );
        }

        let server = Server::start(&profile, workspace.path());
        assert_eq!(
            submit(&server, first_submission, &[1, -5, 8]),
            (200, first.clone())
        );
        assert_eq!(submit(&server, first_submission, &[1]).0, 409);
        let (status, duplicate_input) = submit(&server, uuid::Uuid::new_v4(), &[1, -5, 8]);
        assert_eq!(status, 200, "{duplicate_input}");
        assert_ne!(first["execution_id"], duplicate_input["execution_id"]);
        assert_eq!(first["result"], duplicate_input["result"]);
        assert_eq!(server.request("GET", "/sessions", None), (200, json!([])));
        assert!(!workspace.path().join("sessions").exists());
    }
}

fn wait_for_observers(path: &Path, rows: usize) -> Vec<Value> {
    let deadline = std::time::Instant::now() + HTTP_TIMEOUT;
    loop {
        let observed = fs::read_to_string(path).unwrap_or_default();
        let lines = observed
            .lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect::<Vec<_>>();
        if lines.len() >= rows {
            return lines;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "observer timeout: {observed}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
#[ignore = "requires the private store worker plus Python 3 on PATH"]
fn standalone_domain_observers_see_only_new_durable_completions() {
    let worker = std::env::var_os("PROTEUS_TEST_PRIVATE_RECORD_STORE_MODULE")
        .expect("provide a private record-store worker for the HTTP process test");
    let worker = fs::canonicalize(worker).unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let profile = workspace.path().join("config.json");
    let log = workspace.path().join("observations");
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/domain_observer.py");
    let mut config = serde_json::to_value(test_model::config()).unwrap();
    config["app_server"]["standalone_operations"] = json!({
        "root": workspace.path().join("executions"),
        "store_worker": worker,
        "observers": {
            "aggregate/completed/v1": ["audit", "metrics"]
        },
    });
    for mode in ["audit", "metrics", "unused", "invalid", "slow"] {
        config["components"][mode] = json!({
            "command": "python3",
            "args": [fixture, mode, log],
            "exports": {"domain_observer": {(mode): {}}},
        });
    }
    fs::write(&profile, serde_json::to_vec(&config).unwrap()).unwrap();
    let key = uuid::Uuid::new_v4();
    let server = Server::start(&profile, workspace.path());
    let (status, result) = submit(&server, key, &[2, 5]);
    assert_eq!(status, 200, "{result}");
    assert_eq!(result["result"]["sum"], 7);
    let id = &result["execution_id"];
    let exact_point = json!({"owner":"aggregate","name":"completed","version":1});
    let first = [
        json!(["audit", id, exact_point]),
        json!(["metrics", id, {"count":2,"range":3}]),
    ];
    assert_eq!(wait_for_observers(&log, 2), first);
    drop(server);

    // The second launch reads the first result and swaps the two observers.
    // The failing and timed-out observers have no effect on the new result
    // and cannot prevent the final metrics observer from running.
    config["app_server"]["standalone_operations"]["observers"]["aggregate/completed/v1"] =
        json!(["metrics", "invalid", "slow", "audit"]);
    fs::write(&profile, serde_json::to_vec(&config).unwrap()).unwrap();
    let server = Server::start(&profile, workspace.path());
    let read_path = format!("/executions/{}", id.as_str().unwrap());
    assert_eq!(
        server.request("GET", &read_path, None),
        (200, result.clone())
    );
    assert_eq!(submit(&server, key, &[2, 5]), (200, result.clone()));
    assert_eq!(submit(&server, key, &[1]).0, 409);

    let (status, other) = submit(&server, uuid::Uuid::new_v4(), &[100]);
    assert_eq!(status, 200, "{other}");
    assert_eq!(other["result"]["sum"], 100);
    let other_id = &other["execution_id"];
    let observed = wait_for_observers(&log, 6);
    assert_eq!(&observed[..2], &first);
    assert_eq!(
        observed[2..],
        [
            json!(["metrics", other_id, {"count":1,"range":0}]),
            json!(["invalid", other_id, exact_point]),
            json!(["slow", other_id, exact_point]),
            json!(["audit", other_id, exact_point]),
        ]
    );
    assert_eq!(server.request("GET", "/sessions", None), (200, json!([])));
}

#[path = "standalone_operations/generations.rs"]
mod generations;

#[path = "standalone_operations/observations.rs"]
mod observations;

#[path = "standalone_operations/reports.rs"]
mod reports;
