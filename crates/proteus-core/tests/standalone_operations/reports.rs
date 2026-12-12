//! Reports cross the normal HTTP boundary and use real process-backed logs.
use super::*;
use uuid::Uuid;

const ENDPOINT: &str = "/executions/reports";

fn fetch_report(server: &Server, report_id: Uuid) -> (u16, Value) {
    server.request("GET", &format!("{ENDPOINT}/{report_id}"), None)
}

fn report_input(report_id: Uuid, ids: &[Value]) -> Value {
    json!({"report_id": report_id, "execution_ids": ids})
}

fn open_stream(server: &Server, input: &Value, connection: &str) -> TcpStream {
    let body = input.to_string();
    let mut socket = TcpStream::connect_timeout(&server.address, HTTP_TIMEOUT).unwrap();
    socket.set_read_timeout(Some(HTTP_TIMEOUT)).unwrap();
    socket.set_write_timeout(Some(HTTP_TIMEOUT)).unwrap();
    write!(
        socket,
        "POST {ENDPOINT} HTTP/1.1\r\nHost: {}\r\nConnection: {connection}\r\nAuthorization: Bearer {TOKEN}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        server.address,
        body.len(),
    ).unwrap();
    socket
}

/// Decode HTTP framing independently from NDJSON framing. A transport chunk is
/// allowed to contain part of a line or more than one line.
pub(super) fn stream(server: &Server, input: &Value) -> Vec<Value> {
    let mut reader = BufReader::new(open_stream(server, input, "close"));
    let mut headers = String::new();
    while reader.read_line(&mut headers).unwrap() > 0 && !headers.ends_with("\r\n\r\n") {}
    assert!(headers.starts_with("HTTP/1.1 200"), "{headers}");
    let headers = headers.to_ascii_lowercase();
    assert!(headers.contains("content-type: application/x-ndjson"));
    assert!(headers.contains("cache-control: no-store"));
    let mut output = Vec::new();
    if headers.contains("transfer-encoding: chunked") {
        loop {
            let mut size = String::new();
            reader.read_line(&mut size).unwrap();
            let size = usize::from_str_radix(size.trim(), 16).unwrap();
            if size == 0 {
                break;
            }
            assert!(size <= 32 * 1024);
            let offset = output.len();
            output.resize(offset + size, 0);
            reader.read_exact(&mut output[offset..]).unwrap();
            let mut end = [0; 2];
            reader.read_exact(&mut end).unwrap();
            assert_eq!(&end, b"\r\n");
        }
    } else {
        reader.read_to_end(&mut output).unwrap();
    }
    let text = String::from_utf8(output).unwrap();
    assert!(text.ends_with('\n'));
    text.lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[test]
fn malformed_report_requests_and_missing_sources_write_nothing() {
    let workspace = tempfile::tempdir().unwrap();
    let profile = workspace.path().join("profile.toml");
    fs::write(
        &profile,
        "[app_server.standalone_operations]\nroot='operations'\n",
    )
    .unwrap();
    let server = Server::operations(&profile, workspace.path());
    let id = Uuid::new_v4();
    let other = json!(Uuid::new_v4());
    let too_many = (0..65).map(|_| json!(Uuid::new_v4())).collect::<Vec<_>>();
    for input in [
        report_input(id, &[]),
        report_input(id, &[other.clone(), other.clone()]),
        report_input(id, &too_many),
        report_input(Uuid::nil(), std::slice::from_ref(&other)),
        report_input(id, &[json!(Uuid::nil())]),
        report_input(id, &[json!("../other")]),
        json!({"report_id":id, "execution_ids":[other], "path":"../write"}),
    ] {
        let (status, response) = server.request("POST", ENDPOINT, Some(input));
        assert_eq!(status, 400, "{response}");
    }
    assert_eq!(
        server.request("GET", "/executions/reports/invalid", None).0,
        400
    );
    assert_eq!(fetch_report(&server, id).0, 404);
    assert_eq!(
        stream(&server, &report_input(id, &[other])),
        [json!({"type":"failed", "code":"not_found"})]
    );
    assert_eq!(fetch_report(&server, id).0, 404);
    assert!(!workspace.path().join("operations").exists());
    assert_eq!(server.request("GET", "/sessions", None), (200, json!([])));
}

#[test]
#[ignore = "requires the paired private worker and Python 3"]
fn ordered_reports_replay_without_the_worker_and_never_recompute_or_republish() {
    let worker =
        fs::canonicalize(std::env::var_os("PROTEUS_TEST_PRIVATE_RECORD_STORE_MODULE").unwrap())
            .unwrap();
    for storage in ["jsonl", "sqlite"] {
        let workspace = tempfile::tempdir().unwrap();
        let root = workspace.path();
        let profile = root.join("config.json");
        let operations = root.join("operations");
        let log = root.join("published");
        let fixture =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/domain_observer.py");
        let mut config = json!({
            "app_server":{"standalone_operations": {
                "root":"operations", "storage": storage, "store_worker":worker,
                "observers":{"execution_report/published/v1":["report"]}
            }},
            "components":{"observer": {
                "command":"python3", "args":["-B", fixture, "report", log],
                "exports":{"domain_observer":{"report":{}}}
            }}
        });
        fs::write(&profile, serde_json::to_vec(&config).unwrap()).unwrap();
        let server = Server::operations(&profile, root);
        let mut rows = Vec::new();
        for n in 0..10 {
            let (status, result) = submit(&server, Uuid::new_v4(), &[n, 5, -2]);
            assert_eq!(status, 200, "{result}");
            rows.push(json!({"execution_id": result["execution_id"],"result":result["result"]}));
        }
        rows.reverse();
        let ids: Vec<_> = rows.iter().map(|row| row["execution_id"].clone()).collect();
        let id = Uuid::new_v4();
        let previous = store_bytes(&operations);
        let upstream_error = report_input(id, &[ids[0].clone(), json!(Uuid::new_v4())]);
        assert_eq!(
            stream(&server, &upstream_error),
            [
                json!({"type":"row", "row": rows[0]}),
                json!({"type":"failed", "code":"not_found"}),
            ]
        );
        assert_eq!(fetch_report(&server, id).0, 404);
        assert!(previous == store_bytes(&operations));
        assert!(!log.exists());

        let input = report_input(id, &ids);
        let barrier = Barrier::new(2);
        let updates = std::thread::scope(|scope| {
            let create = || {
                barrier.wait();
                stream(&server, &input)
            };
            let concurrent = scope.spawn(create);
            let delivered = create();
            assert_eq!(concurrent.join().unwrap(), delivered);
            delivered
        });
        assert_eq!(updates.len(), rows.len() + 1);
        for (row, update) in rows.iter().zip(&updates) {
            assert_eq!(*update, json!({"type":"row","row":row}));
        }
        let (status, report) = fetch_report(&server, id);
        assert_eq!(status, 200, "{report}");
        assert_eq!(report["report_id"], json!(id));
        assert_eq!(report["rows"], json!(rows));
        let decoded: proteus_contracts::app_protocol::execution::ExecutionReport =
            serde_json::from_value(report.clone()).unwrap();
        let canonical = serde_json::to_vec(
            &proteus_contracts::app_protocol::execution::report_checksum_input(id, &decoded.rows),
        )
        .unwrap();
        let digest = ring::digest::digest(&ring::digest::SHA256, &canonical);
        let expected: String = digest
            .as_ref()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        assert_eq!(decoded.sha256, expected);
        assert_eq!(
            updates[rows.len()],
            json!({
                "type":"completed", "report_id":id, "count":10, "sha256":report["sha256"]
            })
        );
        assert_eq!(wait_for_observers(&log, 1), [json!(["report", id, 10])]);
        let mut reversed = ids.clone();
        reversed.reverse();
        assert_eq!(
            server
                .request("POST", ENDPOINT, Some(report_input(id, &reversed)))
                .0,
            409
        );
        assert_eq!(fetch_report(&server, id), (200, report.clone()));
        drop(server);
        let snapshot = store_bytes(&operations);
        assert_eq!(snapshot.len(), previous.len() + 1);
        for (path, bytes) in previous {
            assert!(snapshot[&path] == bytes);
        }

        // Reopening the artifact does not need a working producer or log adapter.
        config["app_server"]["standalone_operations"]["store_worker"] = json!(root.join("absent"));
        fs::write(&profile, serde_json::to_vec(&config).unwrap()).unwrap();
        let server = Server::operations(&profile, root);
        assert_eq!(fetch_report(&server, id), (200, report));
        assert_eq!(stream(&server, &input), updates);
        let unavailable = Uuid::new_v4();
        assert_eq!(
            stream(&server, &report_input(unavailable, &ids)),
            [json!({"type":"failed","code":"unavailable"})]
        );
        assert_eq!(fetch_report(&server, unavailable).0, 404);
        assert!(snapshot == store_bytes(&operations));
        assert_eq!(fs::read_to_string(&log).unwrap().lines().count(), 1);
        assert_eq!(server.request("GET", "/sessions", None), (200, json!([])));
        assert!(!root.join("sessions").exists());

        let artifact = operations.join(format!("execution-report-{id}.json"));
        fs::write(&artifact, b"invalid report bytes").unwrap();
        assert_eq!(fetch_report(&server, id).0, 503);
        assert_eq!(server.request("POST", ENDPOINT, Some(input)).0, 503);
        assert_eq!(fs::read(artifact).unwrap(), b"invalid report bytes");
    }
}

#[test]
#[ignore = "requires the paired private worker and Python 3"]
fn a_slow_second_reader_does_not_stall_delivery_or_disconnect_cancellation() {
    use std::{
        net::Shutdown,
        os::unix::fs::{PermissionsExt, symlink},
    };
    let worker =
        fs::canonicalize(std::env::var_os("PROTEUS_TEST_PRIVATE_RECORD_STORE_MODULE").unwrap())
            .unwrap();
    for storage in ["jsonl", "sqlite"] {
        let workspace = tempfile::tempdir().unwrap();
        let root = workspace.path();
        let profile = root.join("profile.json");
        let setup = |binary: &Path| {
            fs::write(
                &profile,
                serde_json::to_vec(&json!({
                    "app_server":{"standalone_operations":{
                        "root":"operations", "storage":storage, "store_worker":binary
                    }}
                }))
                .unwrap(),
            )
            .unwrap();
            Server::operations(&profile, root)
        };
        let server = setup(&worker);
        let ids = [9, 17].map(|n| {
            let (status, row) = submit(&server, Uuid::new_v4(), &[n]);
            assert_eq!(status, 200, "{row}");
            row["execution_id"].clone()
        });
        drop(server);
        let before = store_bytes(&root.join("operations"));
        let barrier = root.join("delayed-reader");
        fs::write(
            &barrier,
            include_bytes!("../fixtures/report_read_barrier.py"),
        )
        .unwrap();
        fs::set_permissions(&barrier, fs::Permissions::from_mode(0o700)).unwrap();
        symlink(&worker, root.join("private-worker")).unwrap();
        let server = setup(&barrier);
        let id = Uuid::new_v4();
        let input = report_input(id, &ids);
        let mut socket = open_stream(&server, &input, "keep-alive");
        socket
            .set_read_timeout(Some(Duration::from_secs(4)))
            .unwrap();
        let mut reader = BufReader::new(&mut socket);
        let mut line = String::new();
        while !line.contains(ids[0].as_str().unwrap()) {
            line.clear();
            assert_ne!(reader.read_line(&mut line).unwrap(), 0);
        }
        assert!(line.contains("\"type\":\"row\""));
        let wait = |name| {
            let stop = std::time::Instant::now() + Duration::from_secs(4);
            while !root.join(name).exists() {
                assert!(
                    std::time::Instant::now() < stop,
                    "barrier {name} did not run"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
        };
        wait("waiting-reader");
        socket.shutdown(Shutdown::Both).unwrap();
        drop(socket);
        // The client has disconnected while the second worker still cannot
        // acknowledge startup. Only the first row has reached the socket.
        std::thread::sleep(Duration::from_millis(150));
        fs::write(root.join("release-reader"), b"ready").unwrap();
        wait("released-reader");
        let path = format!("/executions/{}", ids[1].as_str().unwrap());
        assert_eq!(server.request("GET", &path, None).0, 200);
        assert_eq!(fetch_report(&server, id).0, 404);
        assert!(before == store_bytes(&root.join("operations")));
        let replay = stream(&server, &input);
        assert_eq!(replay.len(), 3);
        assert_eq!(replay[2]["type"], "completed");
        assert_eq!(fetch_report(&server, id).0, 200);
    }
}
