use super::*;
use crate::{
    app_server::AgentAppServer,
    app_server::AppServerEvent,
    contracts::CancellationToken,
    domain::{PermissionMode, ToolCall, new_call_id},
};

#[test]
fn package_fingerprint_tracks_semantic_changes_and_keeps_only_digests() {
    let root = tempfile::tempdir().unwrap();
    let mut config = crate::test_model::config();
    config
        .addons
        .plugins
        .push(crate::domain::AgentPluginConfig {
            path: root.path().to_owned(),
            enabled: false,
            data_key: None,
        });
    let manifest = root.path().join("plugin.json");
    std::fs::write(&manifest, r#"{"name":"test","version":"1"}"#).unwrap();
    let original = Fingerprint::new(&config, root.path()).unwrap();
    std::fs::write(&manifest, r#"{ "name": "test", "version": "1" }"#).unwrap();
    assert!(original == Fingerprint::new(&config, root.path()).unwrap());
    std::fs::write(root.path().join("mcp.json"), r#"{"servers":{}}"#).unwrap();
    let changed = Fingerprint::new(&config, root.path()).unwrap();
    assert_ne!(original.packages, changed.packages);
    assert_eq!(original.config, changed.config);
    assert_eq!(std::mem::size_of::<Fingerprint>(), 64);
}

#[test]
fn fingerprint_matches_compact_json_across_buffer_boundaries() {
    for n in [0, 1, 127, 128, 129, 4095, 4096, 4097, 8193] {
        let documents = vec![
            serde_json::json!({"name":"пакет","body":"x".repeat(n)}),
            serde_json::json!({"quote":"\"","rows": [true, null, 3]}),
        ];
        let bytes = serde_json::to_vec(&documents).unwrap();
        assert_eq!(
            json_digest(&documents).unwrap().as_ref(),
            ring::digest::digest(&SHA256, &bytes).as_ref()
        );
    }
}

// Do not use reference processes here: none of the selected slots needs one.
async fn isolated_observation_fixture(workspace: &Path, path: &Path) -> (AppServerHandle, String) {
    let config = AppConfig {
        active_provider: None,
        ..AppConfig::default()
    };
    let source = toml::to_string(&config).unwrap();
    std::fs::write(path, &source).unwrap();
    let config = AppConfig::load(Some(path)).await.unwrap();
    assert!(config.active_provider.is_none() && config.components.is_empty());
    // Suppress the real interval watcher. The caller installs only a controlled one.
    let handle = AgentAppServer::launch(config, workspace.to_path_buf(), None)
        .await
        .unwrap();
    (handle, source)
}

#[tokio::test]
async fn dropped_session_is_not_owned_by_pending_profile_observation() {
    let workspace = tempfile::tempdir().unwrap();
    let path = workspace.path().join("config.toml");
    let (handle, _) = isolated_observation_fixture(workspace.path(), &path).await;
    let owner = std::sync::Arc::downgrade(&handle.inner);
    let (polling, ticks) = Polling::controlled();
    start_with_polling(&handle, path, polling).await;

    let (entered, wait_entered) = tokio::sync::oneshot::channel();
    let (release, wait_release) = tokio::sync::oneshot::channel();
    let (done, wait_done) = tokio::sync::oneshot::channel();
    let now = Instant::now();
    let blocked = polling::Poll::controlled(now, false, done).with_before_observation(async move {
        let _ = entered.send(());
        let _ = wait_release.await;
    });
    assert!(ticks.send(blocked).is_ok());
    tokio::time::timeout(Duration::from_secs(3), wait_entered)
        .await
        .unwrap()
        .unwrap();
    drop(handle);
    let retained_during_read = owner.upgrade().is_some();

    // Queue a second tick while the first is suspended, then always release the
    // first read, including on the baseline red path.
    let (again, wait_again) = tokio::sync::oneshot::channel();
    let (second_done, wait_second_done) = tokio::sync::oneshot::channel();
    let second = polling::Poll::controlled(now + Duration::from_secs(4), false, second_done)
        .with_before_observation(async move {
            let _ = again.send(());
        });
    assert!(ticks.send(second).is_ok());
    assert!(release.send(()).is_ok());

    let first = tokio::time::timeout(Duration::from_secs(3), wait_done)
        .await
        .unwrap()
        .unwrap();
    let second = tokio::time::timeout(Duration::from_secs(3), wait_second_done)
        .await
        .unwrap()
        .unwrap();
    assert!(first.scanned && !first.refresh_attempted);
    assert!(!second.scanned && !second.refresh_attempted);
    assert!(wait_again.await.is_err(), "an ownerless watcher read again");
    assert!(owner.upgrade().is_none());
    assert!(
        !retained_during_read,
        "profile observation held the closed session"
    );
}

#[tokio::test]
async fn controlled_profile_observation_keeps_error_and_recovery_debounced() {
    let workspace = tempfile::tempdir().unwrap();
    let path = workspace.path().join("config.toml");
    let (handle, original) = isolated_observation_fixture(workspace.path(), &path).await;
    let epoch = handle.runtime.module_epoch().await;
    let mut events = handle.subscribe();
    let (polling, ticks) = Polling::controlled();
    start_with_polling(&handle, path.clone(), polling).await;
    let mut now = Instant::now();

    std::fs::write(&path, "unterminated = [").unwrap();
    for index in 0..5 {
        if index == 3 {
            std::fs::write(&path, &original).unwrap();
        }
        let (done, wait_done) = tokio::sync::oneshot::channel();
        assert!(
            ticks
                .send(polling::Poll::controlled(now, false, done))
                .is_ok()
        );
        now += Duration::from_secs(4);
        let report = tokio::time::timeout(Duration::from_secs(3), wait_done)
            .await
            .unwrap()
            .unwrap();
        assert!(report.scanned && !report.refresh_attempted);
        assert_eq!(handle.runtime.module_epoch().await, epoch);
        assert_eq!(
            handle.profile_error.lock().await.is_some(),
            (1..=3).contains(&index)
        );

        let mut notifications = Vec::new();
        while let Ok(event) = events.try_recv() {
            match event {
                AppServerEvent::ProfileReloadStatus { error } => {
                    notifications.push(error.is_some())
                }
                AppServerEvent::ModulesReloaded { .. } => {
                    panic!("passive read reloaded the runtime")
                }
                _ => {}
            }
        }
        match index {
            1 => assert_eq!(notifications, [true]),
            4 => assert_eq!(notifications, [false]),
            _ => assert!(notifications.is_empty()),
        }
    }
    drop(ticks);
    handle.shutdown().await;
}

async fn next_reload(events: &mut tokio::sync::broadcast::Receiver<AppServerEvent>) {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if matches!(
                events.recv().await.unwrap(),
                AppServerEvent::ModulesReloaded { .. }
            ) {
                break;
            }
        }
    })
    .await
    .unwrap();
}

async fn next_error(events: &mut tokio::sync::broadcast::Receiver<AppServerEvent>) {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if matches!(
                events.recv().await.unwrap(),
                AppServerEvent::ProfileReloadStatus { error: Some(_) }
            ) {
                break;
            }
        }
    })
    .await
    .unwrap();
}

async fn skill(handle: &AppServerHandle) -> crate::domain::ToolResult {
    handle
        .runtime
        .execute_tool(
            ToolCall::new(new_call_id(), "skill", serde_json::json!({"name":"review"})),
            CancellationToken::new(),
        )
        .await
        .unwrap()
}

#[tokio::test]
async fn file_and_ui_updates_reach_other_open_sessions_and_bad_source_preserves_the_epoch() {
    let workspace = tempfile::tempdir().unwrap();
    let configs = tempfile::tempdir().unwrap();
    let path = configs.path().join("config.toml");
    let fragment = configs.path().join("selection.toml");
    std::fs::create_dir(workspace.path().join(".git")).unwrap();
    let skills = workspace.path().join(".proteus/skills/review");
    std::fs::create_dir_all(&skills).unwrap();
    std::fs::write(
        skills.join("SKILL.md"),
        "---\nname: review\ndescription: Test\n---\nInstructions.\n",
    )
    .unwrap();
    let mut config = crate::test_model::config();
    config.permissions.mode = PermissionMode::Normal;
    config.components.insert("capabilities".into(),serde_json::from_value(serde_json::json!({
        "command":crate::test_model::reference_module(),"exports":{"tool":{"reference.tools":{}},"context_provider":{"skills":{}},"policy":{"allow_all":{}}}
    })).unwrap());
    config.modules.policy = Some("allow_all".into());
    config.tools.enabled = vec!["skill".into()];
    let mut document = toml::Value::try_from(&config).unwrap();
    document.as_table_mut().unwrap().remove("modules");
    document.as_table_mut().unwrap().remove("addons");
    let source = format!(
        "include = 'selection.toml'\n{}",
        toml::to_string_pretty(&document).unwrap()
    );
    std::fs::write(&path, &source).unwrap();
    let selection = "[modules]\npolicy='allow_all'\n";
    std::fs::write(&fragment, selection).unwrap();
    let first = AgentAppServer::launch(
        AppConfig::load(Some(&path)).await.unwrap(),
        workspace.path().to_path_buf(),
        Some(&path),
    )
    .await
    .unwrap();
    let second = AgentAppServer::launch(
        AppConfig::load(Some(&path)).await.unwrap(),
        workspace.path().to_path_buf(),
        Some(&path),
    )
    .await
    .unwrap();
    let mut first_events = first.subscribe();
    let mut second_events = second.subscribe();
    first
        .set_permission_mode(PermissionMode::Auto)
        .await
        .unwrap();
    second
        .set_permission_mode(PermissionMode::Plan)
        .await
        .unwrap();
    assert!(skill(&first).await.ok);
    assert!(skill(&second).await.ok);
    // Includes are read through the same parser, not a special watcher schema.
    std::fs::write(
        &fragment,
        format!("{selection}[addons]\ndisabled_skills=['review']\n"),
    )
    .unwrap();
    tokio::join!(
        next_reload(&mut first_events),
        next_reload(&mut second_events)
    );
    assert!(!skill(&first).await.ok);
    assert!(!skill(&second).await.ok);
    assert_eq!(first.permission_mode().await, PermissionMode::Auto);
    assert_eq!(second.permission_mode().await, PermissionMode::Plan);
    let epoch = first.runtime.module_epoch().await;
    std::fs::write(&fragment, "[modules]\npolicy='not-registered'\n").unwrap();
    tokio::join!(
        next_error(&mut first_events),
        next_error(&mut second_events)
    );
    assert_eq!(first.runtime.module_epoch().await, epoch);
    assert_eq!(first.permission_mode().await, PermissionMode::Auto);
    assert_eq!(second.permission_mode().await, PermissionMode::Plan);
    assert!(
        !skill(&first).await.ok,
        "bad profile must not undo the last valid availability"
    );
    assert!(first.addons_snapshot().await.reload_error.is_some());
    std::fs::write(&fragment, selection).unwrap();
    tokio::join!(
        next_reload(&mut first_events),
        next_reload(&mut second_events)
    );
    assert!(skill(&first).await.ok);
    assert!(first.addons_snapshot().await.reload_error.is_none());
    assert_eq!(first.permission_mode().await, PermissionMode::Auto);
    assert_eq!(second.permission_mode().await, PermissionMode::Plan);
    let mut update = first.addons_snapshot().await.settings;
    update.addons.disabled_skills = vec!["review".into()];
    first.set_addons(update).await.unwrap();
    next_reload(&mut second_events).await;
    assert!(
        !skill(&second).await.ok,
        "UI save must propagate through the profile to another session"
    );
    assert_eq!(first.permission_mode().await, PermissionMode::Auto);
    assert_eq!(second.permission_mode().await, PermissionMode::Plan);
    assert_eq!(
        AppConfig::load(Some(&path)).await.unwrap().permissions.mode,
        PermissionMode::Normal,
        "unrelated saves must not persist either session's override"
    );

    // An actual profile-default change still replaces both session overrides.
    second
        .set_permission_mode(PermissionMode::Normal)
        .await
        .unwrap();
    first
        .set_config_builder(
            Default::default(),
            None,
            Default::default(),
            None,
            None,
            Some(PermissionMode::Plan),
        )
        .await
        .unwrap();
    next_reload(&mut second_events).await;
    assert_eq!(first.permission_mode().await, PermissionMode::Plan);
    assert_eq!(second.permission_mode().await, PermissionMode::Plan);
    first.shutdown().await;
    second.shutdown().await;
}

#[tokio::test]
async fn instruction_file_edits_reload_without_touching_the_profile() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("config.toml");
    let rules = root.path().join("rules.md");
    std::fs::write(&rules, "first rules").unwrap();
    let mut config = crate::test_model::config();
    config.instructions = vec![
        serde_json::from_value(serde_json::json!({
            "kind":"System", "priority":100, "file":"rules.md"
        }))
        .unwrap(),
    ];
    std::fs::write(&path, toml::to_string(&config).unwrap()).unwrap();
    let server = AgentAppServer::launch(
        AppConfig::load(Some(&path)).await.unwrap(),
        root.path().to_path_buf(),
        None,
    )
    .await
    .unwrap();
    let mut events = server.subscribe();
    let (polling, ticks) = Polling::controlled();
    start_with_polling(&server, path, polling).await;
    let now = Instant::now();
    let tick = || async {
        let (done, report) = tokio::sync::oneshot::channel();
        assert!(
            ticks
                .send(polling::Poll::controlled(now, false, done))
                .is_ok()
        );
        tokio::time::timeout(Duration::from_secs(5), report)
            .await
            .expect("profile poll must complete")
            .expect("watcher must report the poll")
    };

    // Two observations establish the debounced baseline. The unchanged
    // profile must then take the cheap metadata path.
    for _ in 0..2 {
        let unchanged = tick().await;
        assert!(unchanged.scanned && !unchanged.refresh_attempted);
    }
    assert!(!tick().await.scanned);
    let epoch = server.runtime.module_epoch().await;
    // Keep the same length but give the edit an explicit metadata signal,
    // independent of the filesystem's timestamp granularity.
    let before = std::fs::metadata(&rules).unwrap().modified().unwrap();
    std::fs::write(&rules, "other rules").unwrap();
    std::fs::File::options()
        .write(true)
        .open(&rules)
        .unwrap()
        .set_modified(before.checked_add(Duration::from_secs(2)).unwrap())
        .unwrap();
    let changed = tick().await;
    assert!(
        changed.scanned,
        "editing only the instructions must invalidate metadata"
    );
    assert!(
        !changed.refresh_attempted,
        "one observation is not stable yet"
    );
    let debounced = tick().await;
    assert!(debounced.scanned && debounced.refresh_attempted);
    next_reload(&mut events).await;
    assert!(server.runtime.module_epoch().await > epoch);
    assert_eq!(
        server.authored_profile().await.instructions[0]
            .text
            .as_deref(),
        Some("other rules")
    );
    server.shutdown().await;
}

#[tokio::test]
async fn watcher_does_not_keep_a_dropped_handle_alive() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let handle = AgentAppServer::launch(
        crate::test_model::config(),
        dir.path().to_path_buf(),
        Some(&path),
    )
    .await
    .unwrap();
    let owner = std::sync::Arc::downgrade(&handle.inner);
    drop(handle);
    tokio::time::timeout(Duration::from_secs(2), async {
        while owner.upgrade().is_some() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn inline_role_watches_physical_source_and_ui_save_keeps_parent_and_siblings() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("agent.json");
    let child = serde_json::to_value(crate::test_model::config()).unwrap();
    let sibling = child.clone();
    let mut document = child.clone();
    document["permissions"]["mode"] = serde_json::json!("plan");
    document["agent_control"]["roles"] = serde_json::json!([
        { "name": "explore", "description": "Reader", "config": child },
        { "name": "coder", "description": "Writer", "config": sibling }
    ]);
    std::fs::write(&path, serde_json::to_vec_pretty(&document).unwrap()).unwrap();
    let selected = crate::core::config_reference(&path, "explore").unwrap();
    let server = AgentAppServer::launch(
        AppConfig::load(Some(&selected)).await.unwrap(),
        directory.path().to_path_buf(),
        Some(&selected),
    )
    .await
    .unwrap();
    let mut events = server.subscribe();
    document["agent_control"]["roles"][0]["config"]["permissions"]["mode"] =
        serde_json::json!("auto");
    std::fs::write(&path, serde_json::to_vec_pretty(&document).unwrap()).unwrap();
    next_reload(&mut events).await;
    assert_eq!(
        server.authored_profile().await.permissions.mode,
        PermissionMode::Auto
    );
    assert_eq!(server.permission_mode().await, PermissionMode::Auto);

    server
        .set_config_builder(
            Default::default(),
            None,
            Default::default(),
            None,
            None,
            Some(PermissionMode::Normal),
        )
        .await
        .unwrap();
    let saved: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(saved["permissions"]["mode"], "plan");
    assert_eq!(
        saved["agent_control"]["roles"][1],
        document["agent_control"]["roles"][1]
    );
    assert_eq!(
        saved["agent_control"]["roles"][0]["config"]["permissions"]["mode"],
        "normal"
    );
    assert_eq!(
        AppConfig::load(Some(&selected))
            .await
            .unwrap()
            .permissions
            .mode,
        PermissionMode::Normal
    );
    assert!(!selected.exists());
    server.shutdown().await;
}

#[test]
fn controlled_poll_source_does_not_need_a_timer_driver() {
    // Construct the manual source before entering any runtime.
    let (mut source, requests) = Polling::controlled();
    let now = Instant::now();
    let (done, report) = tokio::sync::oneshot::channel();
    assert!(
        requests
            .send(polling::Poll::controlled(now, false, done))
            .is_ok()
    );
    drop(requests);

    tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(async {
            let mut poll = source.next().await.unwrap();
            assert_eq!(poll.now, now);
            poll.record_scan();
            drop(poll);
            assert!(report.await.unwrap().scanned);
            assert!(source.next().await.is_none());
        });
}
