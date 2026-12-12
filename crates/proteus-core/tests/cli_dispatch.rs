use std::process::Command;

#[test]
fn malformed_commands_fail_before_config_loading_or_inference() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("broken.toml");
    std::fs::write(&config, "invalid = [").unwrap();
    for args in [
        vec!["server", "stdio", "--new-session"],
        vec!["server"],
        vec!["server", "web"],
        vec!["tui", "extra"],
        vec!["tui", "--config", "wrong-position"],
        vec!["server", "acp", "extra"],
        vec!["server", "http", "--new-session"],
        vec!["modules"],
        vec!["modules", "list", "extra"],
        vec!["tools", "ls"],
        vec!["tools"],
        vec!["tools", "list", "extra"],
        vec!["doctor", "extra"],
        vec!["inspect", "plan", "--unknown"],
        vec!["replay", "unknown"],
        vec!["eval", "report"],
        vec!["init", "coding", "extra"],
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_proteus"))
            .arg("--config")
            .arg(&config)
            .args(&args)
            .current_dir(dir.path())
            .output()
            .unwrap();
        assert!(!output.status.success(), "{args:?}");
        assert!(output.stdout.is_empty(), "{args:?}: unexpected stdout");
        let error = String::from_utf8(output.stderr).unwrap();
        assert!(error.contains("usage: proteus"), "{args:?}: {error}");
        assert!(!error.contains("broken.toml"), "config was loaded: {error}");
    }
    assert!(!dir.path().join("sessions").exists());
}

#[test]
fn module_list_moves_manifests_without_running_any_component() {
    use proteus_contracts::domain::ModuleKind;
    use proteus_core::core::{AppConfig, ModuleCatalog};

    let fixture = serde_json::json!({
        "components": {
            "inert": {
                "command": "fixture-component-that-does-not-exist",
                "exports": {
                    "model": {
                        "zeta": {},
                        "α": {"description": "model description • первая"}
                    },
                    "context": {"α": {}}
                }
            }
        }
    });
    let config: AppConfig = serde_json::from_value(fixture.clone()).unwrap();
    let catalog = ModuleCatalog::from_config(&config).unwrap();
    let before = catalog.manifest(ModuleKind::Model, "α").unwrap();
    let buffers = (
        before.id.as_ptr(),
        before.capabilities[0].as_ptr(),
        before.description.as_ref().unwrap().as_ptr(),
    );
    let owned_reference = catalog.manifests();
    let moved = catalog.into_manifests();
    assert_eq!(moved, owned_reference);
    assert_eq!(
        moved
            .iter()
            .map(|m| (m.kind, m.id.as_str()))
            .collect::<Vec<_>>(),
        [
            (ModuleKind::Model, "zeta"),
            (ModuleKind::Model, "α"),
            (ModuleKind::Context, "α"),
        ]
    );
    let matching = &moved[1];
    assert_eq!(
        (
            matching.id.as_ptr(),
            matching.capabilities[0].as_ptr(),
            matching.description.as_ref().unwrap().as_ptr(),
        ),
        buffers
    );

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("fixture.json");
    std::fs::write(&path, serde_json::to_vec(&fixture).unwrap()).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_proteus"))
        .arg("--config")
        .arg(&path)
        .args(["modules", "list"])
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(output.status.success(), "{:?}", output.stderr);
    assert!(output.stderr.is_empty());
    let stdout = std::str::from_utf8(&output.stdout).unwrap();
    let rows: Vec<_> = stdout
        .lines()
        .skip(2)
        .map(|line| {
            let mut columns = line.split_whitespace();
            (columns.next().unwrap(), columns.next().unwrap())
        })
        .collect();
    assert_eq!(rows, [("model", "zeta"), ("model", "α"), ("context", "α")]);
    assert!(stdout.contains("model description • первая"));
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
}

#[test]
fn tui_help_and_redirected_streams_never_load_profile_or_start_inference() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("broken.toml");
    std::fs::write(&config, "invalid = [").unwrap();
    for args in [
        vec!["--help"],
        vec!["tui", "--help"],
        vec!["tui", "-h"],
        vec!["tui"],
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_proteus"))
            .arg("--config")
            .arg(&config)
            .args(&args)
            .current_dir(dir.path())
            .output()
            .unwrap();
        if args == ["tui"] {
            assert!(!output.status.success());
            assert!(String::from_utf8_lossy(&output.stderr).contains("интерактивный терминал"));
        } else {
            assert!(output.status.success(), "{output:?}");
            assert!(String::from_utf8_lossy(&output.stdout).contains("tui"));
        }
    }
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
}
