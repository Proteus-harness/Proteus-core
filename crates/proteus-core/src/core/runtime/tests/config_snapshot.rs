use super::super::execution::ExecutionAdmissionSnapshot;
use super::*;
use crate::{
    contracts::{
        ApprovalRequest, ApprovalResponse, ApprovalTransport, Tool, ToolContext, ToolRegistry,
        ToolSource,
    },
    core::{SessionConfigSnapshot, SessionConfigTool},
    domain::{ToolCall, ToolResult, ToolSafety, ToolSpec},
};
use std::sync::atomic::AtomicUsize;

struct RefreshTool {
    spec: ToolSpec,
    revision: Arc<AtomicUsize>,
    alternate_name: Option<&'static str>,
}

#[async_trait]
impl Tool for RefreshTool {
    fn spec(&self) -> ToolSpec {
        let mut spec = self.spec.clone();
        let revision = self.revision.load(Ordering::Relaxed);
        spec.input_schema["x-revision"] = revision.into();
        if revision != 0
            && let Some(name) = self.alternate_name
        {
            spec.name = name.into();
        }
        spec
    }

    fn model_visible(&self) -> bool {
        self.revision.load(Ordering::Relaxed).is_multiple_of(2)
    }

    async fn invoke(&self, _call: &ToolCall, _ctx: ToolContext) -> Result<ToolResult> {
        unreachable!("snapshot capture does not execute tools")
    }
}

struct SnapshotApproval;

#[async_trait]
impl ApprovalTransport for SnapshotApproval {
    fn can_request_approval(&self) -> bool {
        true
    }

    async fn request_approval(&self, _request: ApprovalRequest) -> Result<ApprovalResponse> {
        unreachable!("snapshot capture does not request approval")
    }
}

fn fixture(count: usize, schema_bytes: usize) -> (ExecutionAdmissionSnapshot, Arc<AtomicUsize>) {
    let mut config = AppConfig::default();
    config.active_provider = None;
    let mut assembly = PreparedAssembly::from_catalog(
        config.clone(),
        std::path::PathBuf::from("."),
        None,
        ModuleCatalog::default(),
    )
    .expect("empty assembly");
    let revision = Arc::new(AtomicUsize::new(0));
    let mut tools = ToolRegistry::new();
    for index in 0..count {
        tools.register_arc(
            ToolSource::Dynamic { origin: "snapshot-cost".into() },
            Arc::new(RefreshTool {
                spec: ToolSpec::new(
                    format!("tool_{index:04}"), "snapshot probe",
                    serde_json::json!({"type":"object", "description":"x".repeat(schema_bytes), "x-revision":0}),
                    ToolSafety::ReadOnly,
                ),
                revision: revision.clone(),
                alternate_name: None,
            }),
        ).expect("tool registration");
    }
    assembly.registry_mut().tools = tools;
    let mut config_snapshot = SessionConfigSnapshot::from_runtime_config(
        &config,
        assembly.registry(),
        PermissionMode::Normal,
        false,
    );
    config_snapshot.profile_name = "сохранённый профиль".into();
    config_snapshot.active_provider = Some("configured-provider".into());
    config_snapshot.model = Some(ModelRef::new("old-provider", "old-model"));
    config_snapshot.ts = 12345;
    let runtime = Arc::new(RuntimeSnapshot::new(
        ModuleEpoch::initial(),
        assembly,
        Some(config_snapshot),
    ));
    let mut reasoning = ReasoningConfig::default();
    reasoning.effort = Some("high".into());
    (
        ExecutionAdmissionSnapshot {
            runtime,
            permission_mode: PermissionMode::Plan,
            model_ref: Some(ModelRef::new("admitted-provider", "admitted-model")),
            reasoning,
            config_snapshot: None,
        },
        revision,
    )
}

// Exact previous implementation of the measured method, from analysis base
// 8d95cd5fe5ef0f7845de059e59338ab75b701bea. Kept only as the benchmark/differential
// baseline; production calls the actual method in runtime/execution.rs.
fn previous_refresh(
    mut snapshot: ExecutionAdmissionSnapshot,
    approval: &dyn ApprovalTransport,
) -> ExecutionAdmissionSnapshot {
    if let Some(mut config) = snapshot.runtime.config_snapshot.clone() {
        config.model = snapshot.model_ref.clone();
        config.tools = SessionConfigTool::capture(&snapshot.runtime.registry.tools);
        config.reasoning = snapshot.reasoning.clone();
        config.permission_mode_default = snapshot.permission_mode;
        config.approval_available = approval.can_request_approval();
        snapshot.config_snapshot = Some(Arc::new(config));
    }
    snapshot
}

#[test]
fn admission_snapshot_refreshes_dynamic_tools_and_preserves_saved_metadata() {
    let (snapshot, revision) = fixture(2, 2048);
    let saved = serde_json::to_value(snapshot.runtime.config_snapshot.as_ref()).unwrap();
    revision.store(1, Ordering::Relaxed);
    let previous = previous_refresh(snapshot.clone(), &SnapshotApproval);
    let current = snapshot.clone().with_config_snapshot(&SnapshotApproval);
    assert_eq!(
        serde_json::to_value(&current.config_snapshot).unwrap(),
        serde_json::to_value(&previous.config_snapshot).unwrap()
    );
    let refreshed = current.config_snapshot.as_ref().unwrap();
    assert_eq!(refreshed.ts, 12345);
    assert_eq!(refreshed.profile_name, "сохранённый профиль");
    assert_eq!(refreshed.model.as_ref(), snapshot.model_ref.as_ref());
    assert_eq!(refreshed.reasoning.effort.as_deref(), Some("high"));
    assert_eq!(refreshed.permission_mode_default, PermissionMode::Plan);
    assert!(refreshed.approval_available);
    assert!(
        refreshed
            .tools
            .iter()
            .all(|tool| tool.spec.input_schema["x-revision"] == 1 && !tool.model_visible)
    );
    assert_eq!(
        serde_json::to_value(snapshot.runtime.config_snapshot.as_ref()).unwrap(),
        saved
    );
    let mut absent = snapshot;
    Arc::make_mut(&mut absent.runtime).config_snapshot = None;
    assert!(
        absent
            .with_config_snapshot(&SnapshotApproval)
            .config_snapshot
            .is_none()
    );
}

#[test]
fn snapshot_keeps_visibility_with_the_owner_of_a_renamed_live_spec() {
    let revision = Arc::new(AtomicUsize::new(0));
    let mut tools = ToolRegistry::new();
    for (key, alias) in [
        ("first", Some("live")),
        ("other", Some("absent")),
        ("live", None),
    ] {
        tools
            .register_with_source(
                ToolSource::Dynamic { origin: key.into() },
                RefreshTool {
                    spec: ToolSpec::new(
                        key,
                        key,
                        serde_json::json!({"type":"object"}),
                        ToolSafety::ReadOnly,
                    ),
                    revision: if alias.is_some() {
                        revision.clone()
                    } else {
                        Arc::default()
                    },
                    alternate_name: alias,
                },
            )
            .unwrap();
    }
    revision.store(1, Ordering::Relaxed);
    let rows = SessionConfigTool::capture(&tools);
    assert_eq!(
        rows.iter()
            .map(|row| (
                row.spec.name.as_str(),
                row.source.as_str(),
                row.model_visible
            ))
            .collect::<Vec<_>>(),
        [
            ("absent", "dynamic:other", false),
            ("live", "dynamic:first", false),
            ("live", "dynamic:live", true),
        ]
    );
    assert!(tools.get("absent").is_none());
}

#[test]
#[ignore = "manual release microbenchmark; run alone with --nocapture --test-threads=1"]
fn snapshot_refresh_cost() {
    use std::{hint::black_box, time::Instant};
    assert!(
        !cfg!(debug_assertions),
        "use --release for cost measurements"
    );
    for (label, count, schema_bytes, iterations) in [
        ("empty", 0, 0, 4096),
        ("small", 16, 128, 1024),
        ("many", 256, 128, 128),
        ("large", 256, 4096, 128),
    ] {
        let (snapshot, _revision) = fixture(count, schema_bytes);
        let old = previous_refresh(snapshot.clone(), &SnapshotApproval);
        let new = snapshot.clone().with_config_snapshot(&SnapshotApproval);
        assert_eq!(
            serde_json::to_value(&old.config_snapshot).unwrap(),
            serde_json::to_value(&new.config_snapshot).unwrap()
        );
        for warmup in 0..256 {
            let output = if warmup % 2 == 0 {
                previous_refresh(snapshot.clone(), &SnapshotApproval)
            } else {
                snapshot.clone().with_config_snapshot(&SnapshotApproval)
            };
            black_box(output);
        }
        let mut samples = Vec::new();
        for round in 0..9 {
            for variant in ["before", "after", "after", "before"] {
                let start = Instant::now();
                for _ in 0..iterations {
                    let output = if variant == "before" {
                        previous_refresh(black_box(snapshot.clone()), &SnapshotApproval)
                    } else {
                        black_box(snapshot.clone()).with_config_snapshot(&SnapshotApproval)
                    };
                    black_box(output);
                }
                samples.push(serde_json::json!({"round":round,"variant":variant,"ns_per_refresh":start.elapsed().as_nanos() as f64 / iterations as f64}));
            }
        }
        println!(
            "AUDIT_CONFIG_SNAPSHOT:{}",
            serde_json::json!({"case":label,"tools":count,"schema_description_bytes_per_tool":schema_bytes,"iterations_per_sample":iterations,"samples":samples,"scope":"ExecutionAdmissionSnapshot::with_config_snapshot including fresh registry capture and output drop; not whole turn"})
        );
    }
}
