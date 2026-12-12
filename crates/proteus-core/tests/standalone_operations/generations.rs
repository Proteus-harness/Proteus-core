use super::*;

fn worker() -> PathBuf {
    fs::canonicalize(
        std::env::var_os("PROTEUS_TEST_PRIVATE_RECORD_STORE_MODULE")
            .expect("provide the paired private record-store worker"),
    )
    .unwrap()
}

fn save_profile(root: &Path, storage: &str, version: &str) -> PathBuf {
    let fixture =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/aggregate_component.py");
    let profile = root.join("config.json");
    let contents = json!({
        "app_server": {"standalone_operations": {
            "root": "executions", "storage": storage, "store_worker": worker(),
            "aggregate": {"component": "numbers"},
        }},
        "components": {"calculator": {
            "command": "python3", "args": [fixture, root],
            "exports": {"aggregate": {"numbers": {"timeout_ms": 20_000}}}
        }},
        "module_config": {"aggregate": {"numbers": {"version": version}}}
    });
    let stage = root.join("next.json");
    fs::write(&stage, serde_json::to_vec(&contents).unwrap()).unwrap();
    fs::rename(stage, &profile).unwrap();
    profile
}

fn wait_for_file(root: &Path, name: &str) {
    let deadline = std::time::Instant::now() + HTTP_TIMEOUT;
    while !root.join(name).exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "worker did not signal {name}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn calls(root: &Path) -> Vec<Value> {
    fs::read_to_string(root.join("calls"))
        .unwrap()
        .lines()
        .map(|row| serde_json::from_str(row).unwrap())
        .collect()
}

#[test]
fn operations_only_profile_starts_without_model_or_session_storage() {
    let root = tempfile::tempdir().unwrap();
    let profile = root.path().join("config.toml");
    fs::write(
        &profile,
        "[app_server.standalone_operations]\nroot='executions'\naggregate='sorted'\n",
    )
    .unwrap();
    let server = Server::operations(&profile, root.path());
    assert_eq!(server.request("GET", "/health", None).0, 200);
    assert_eq!(server.request("GET", "/sessions", None), (200, json!([])));
    assert_eq!(
        server
            .request("POST", "/send", Some(json!({"text":"not a chat"})))
            .0,
        404
    );
    assert_eq!(submit(&server, uuid::Uuid::new_v4(), &[]).0, 400);
    let absent = format!("/executions/{}", uuid::Uuid::new_v4());
    assert_eq!(server.request("GET", &absent, None).0, 404);
    assert!(!root.path().join("sessions").exists());
    assert!(!root.path().join("executions").exists());
    assert_eq!(server.request("POST", "/shutdown", Some(json!({}))).0, 200);
}

#[test]
#[ignore = "requires the paired private store worker and Python 3"]
fn watched_replacement_pins_the_pending_reply_and_preserves_a_valid_generation() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let profile = save_profile(root, "jsonl", "A");
    let server = Server::operations(&profile, root);
    assert!(!root.join("started-A").exists());
    let first = uuid::Uuid::new_v4();
    let (a, b) = std::thread::scope(|threads| {
        let pending = threads.spawn(|| submit(&server, first, &[41]));
        wait_for_file(root, "waiting-for-A");
        save_profile(root, "jsonl", "B");
        wait_for_file(root, "started-B");
        // Startup is signaled inside initialize, before the broker acknowledges it.
        let deadline = std::time::Instant::now() + HTTP_TIMEOUT;
        let other = loop {
            let (status, result) = submit(&server, uuid::Uuid::new_v4(), &[-2, 3, 5]);
            assert_eq!(status, 200, "{result}");
            if calls(root).last() == Some(&json!(["B", [-2, 3, 5]])) {
                break result;
            }
            assert!(std::time::Instant::now() < deadline, "B was not published");
        };
        assert!(!pending.is_finished(), "in-flight A was retired");
        fs::write(root.join("deliver-A"), b"release").unwrap();
        let (status, old) = pending.join().unwrap();
        assert_eq!(status, 200, "{old}");
        (old, other)
    });
    assert_eq!(a["result"]["sum"], 41);
    assert_eq!(b["result"]["sum"], 6);
    assert_ne!(a["execution_id"], b["execution_id"]);
    save_profile(root, "jsonl", "broken");
    wait_for_file(root, "started-broken");
    let (status, next) = submit(&server, uuid::Uuid::new_v4(), &[13]);
    assert_eq!(status, 200, "{next}");
    assert_eq!(calls(root).last(), Some(&json!(["B", [13]])));
    assert_eq!(server.request("GET", "/sessions", None), (200, json!([])));
    drop(server);

    // The current producer cannot start. Neither GET nor an identical retry
    // may ask it to confirm or recalculate the committed result.
    fs::remove_file(root.join("started-broken")).unwrap();
    let before = calls(root);
    let server = Server::operations(&profile, root);
    for result in [&a, &b, &a] {
        let path = format!("/executions/{}", result["execution_id"].as_str().unwrap());
        assert_eq!(server.request("GET", &path, None), (200, result.clone()));
    }
    assert_eq!(submit(&server, first, &[41]), (200, a));
    assert!(!root.join("started-broken").exists());
    assert_eq!(calls(root), before);
    assert!(!root.join("sessions").exists());
}

#[test]
#[ignore = "requires the paired private store worker and Python 3"]
fn pending_conflict_is_distinct_from_corruption_on_both_backends() {
    for storage in ["jsonl", "sqlite"] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let profile = save_profile(root, storage, "refuse");
        let key = uuid::Uuid::new_v4();
        let server = Server::operations(&profile, root);
        assert_eq!(submit(&server, key, &[7]).0, 503);
        drop(server);
        let server = Server::operations(&profile, root);
        let (status, existing) = submit(&server, key, &[7]);
        assert_eq!(status, 200, "{existing}");
        assert_eq!(existing["state"], "pending");
        let report_id = uuid::Uuid::new_v4();
        let report_input =
            json!({"report_id": report_id, "execution_ids": [existing["execution_id"]]});
        assert_eq!(
            reports::stream(&server, &report_input),
            [json!({"type":"failed", "code":"pending"})]
        );
        let report_path = format!("/executions/reports/{report_id}");
        assert_eq!(server.request("GET", &report_path, None).0, 404);
        assert_eq!(submit(&server, key, &[8]).0, 409);
        let path = format!("/executions/{}", existing["execution_id"].as_str().unwrap());
        assert_eq!(server.request("GET", &path, None), (200, existing));
        let operations = root.join("executions");
        let filename = format!("records.{storage}");
        let file = store_bytes(&operations)
            .into_keys()
            .find(|name| name.ends_with(&filename))
            .expect("private journal");
        fs::write(operations.join(file), b"invalid prefix").unwrap();
        assert_eq!(submit(&server, key, &[8]).0, 503);
        assert_eq!(server.request("GET", &path, None).0, 503);
        assert_eq!(
            reports::stream(&server, &report_input),
            [json!({"type":"failed", "code":"unavailable"})]
        );
        assert_eq!(server.request("GET", &report_path, None).0, 404);
        assert_eq!(calls(root), [json!(["refuse", [7]])]);
        assert!(!root.join("sessions").exists());
    }
}

#[test]
#[ignore = "requires the paired private store worker and Python 3"]
fn admission_and_result_points_are_typed_ordered_and_not_replayed() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let profile = save_profile(root, "sqlite", "A");
    let mut config: Value = serde_json::from_slice(&fs::read(&profile).unwrap()).unwrap();
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/domain_observer.py");
    let log = root.join("observations");
    config["app_server"]["standalone_operations"]["observers"] = json!({
        "aggregate/admitted/v1": ["admission"],
        "aggregate/completed/v1": ["metrics"],
    });
    for mode in ["admission", "metrics"] {
        config["components"][mode] = json!({
            "command": "python3", "args": [fixture, mode, log],
            "exports": {"domain_observer": {(mode): {}}},
        });
    }
    fs::write(&profile, serde_json::to_vec(&config).unwrap()).unwrap();
    let server = Server::operations(&profile, root);
    let key = uuid::Uuid::new_v4();
    let (status, first) = submit(&server, key, &[2, -3, 5]);
    assert_eq!(status, 200, "{first}");
    let id = &first["execution_id"];
    let expected = [
        json!(["admission", id, 3]),
        json!(["metrics", id, {"count":3,"range":8}]),
    ];
    assert_eq!(wait_for_observers(&log, 2), expected);
    drop(server);
    let server = Server::operations(&profile, root);
    assert_eq!(submit(&server, key, &[2, -3, 5]), (200, first.clone()));
    assert_eq!(submit(&server, key, &[5]).0, 409);
    let path = format!("/executions/{}", id.as_str().unwrap());
    assert_eq!(server.request("GET", &path, None), (200, first.clone()));
    let (status, next) = submit(&server, uuid::Uuid::new_v4(), &[42]);
    assert_eq!(status, 200, "{next}");
    let second = &next["execution_id"];
    let records = wait_for_observers(&log, 4);
    assert_eq!(&records[..2], &expected);
    assert_eq!(
        records[2..],
        [
            json!(["admission", second, 1]),
            json!(["metrics", second, {"count":1,"range":0}])
        ]
    );
    assert_eq!(calls(root).len(), 2);
}
