//! A consumer crate supplies an observation which is absent from stock Core.
use super::*;
use proteus_contracts::contracts::domain_observer::{ObservationDeclaration, ObservationPayload};
use proteus_core::{
    core::{AppConfig, ModuleCatalog},
    domain_observers::DomainObservers,
};

#[derive(serde::Serialize)]
struct ReadyCounts {
    visible: u32,
    hidden: u32,
}

impl ObservationPayload for ReadyCounts {
    const OWNER: &'static str = "presentation";
    const NAME: &'static str = "ready_counts";
    const VERSION: u16 = 2;
}

#[derive(serde::Serialize)]
struct OtherShape(String);

impl ObservationPayload for OtherShape {
    const OWNER: &'static str = ReadyCounts::OWNER;
    const NAME: &'static str = ReadyCounts::NAME;
    const VERSION: u16 = ReadyCounts::VERSION;
}

#[tokio::test]
async fn external_domain_declares_and_publishes_its_own_typed_point() {
    let workspace = tempfile::tempdir().unwrap();
    let profile = workspace.path().join("config.json");
    let log = workspace.path().join("observed");
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/domain_observer.py");
    let mut config = json!({"app_server": {"standalone_operations": {
        "root": "operations", "observers": {"presentation/ready_counts/v2": ["visible", "hidden"]}
    }}});
    for mode in ["visible", "hidden"] {
        config["components"][mode] = json!({
            "command": "python3",
            "args": ["-B", fixture, mode, log],
            "exports": {"domain_observer": {(mode): {}}}
        });
    }
    fs::write(&profile, serde_json::to_vec(&config).unwrap()).unwrap();
    let declarations = [ObservationDeclaration::of::<ReadyCounts>()];
    let collision = [
        declarations[0].clone(),
        ObservationDeclaration::of::<OtherShape>(),
    ];
    // Neither the profile nor an observer component can introduce a point.
    assert!(AppConfig::load(Some(&profile)).await.is_err());
    assert!(
        AppConfig::load_with_domains(Some(&profile), &[], &collision)
            .await
            .is_err()
    );
    let config = AppConfig::load_with_domains(Some(&profile), &[], &declarations)
        .await
        .unwrap();
    let catalog = ModuleCatalog::from_config(&config).unwrap();
    assert!(DomainObservers::bind(&config, workspace.path(), &catalog, &[]).is_err());
    let observers =
        DomainObservers::bind(&config, workspace.path(), &catalog, &declarations).unwrap();
    observers.publish::<OtherShape>(|| panic!("identical keys do not grant publication"));
    assert!(!log.exists());

    let mut builds = 0;
    observers.publish(|| {
        builds += 1;
        ReadyCounts {
            visible: 11,
            hidden: 3,
        }
    });
    assert_eq!(builds, 1);
    let observed = tokio::task::spawn_blocking(move || wait_for_observers(&log, 2))
        .await
        .unwrap();
    assert_eq!(observed, [json!(["visible", 11]), json!(["hidden", 3])]);
    assert!(!workspace.path().join("operations").exists());
}
