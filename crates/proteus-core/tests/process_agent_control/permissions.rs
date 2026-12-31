use super::*;
use proteus_contracts::{
    contracts::{ApprovalRequest, ApprovalResponse, ApprovalTransport},
    domain::PermissionMode::{Auto, FullAccess, Normal, Plan},
};
use std::sync::atomic::{AtomicUsize, Ordering};

#[derive(Default)]
struct Prompts(AtomicUsize);

#[async_trait::async_trait]
impl ApprovalTransport for Prompts {
    fn can_request_approval(&self) -> bool {
        true
    }

    async fn request_approval(&self, request: ApprovalRequest) -> anyhow::Result<ApprovalResponse> {
        assert_eq!(request.call.name, "web_fetch");
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(ApprovalResponse::approve())
    }
}

#[tokio::test]
async fn process_permissions_are_opt_in_and_scoped_to_the_admitted_turn() {
    let home = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let path = home.path().join("peer.toml");
    let probe =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/agent_permission_probe.py");
    let child = json!({
        "modules": {"workflow": "probe", "policy": "probe"},
        "tools": {"enabled": ["web_fetch"]},
        "components": {"local": {"command": "python3", "args": ["-B", probe],
            "exports": {"workflow": {"probe": {}}, "policy": {"probe": {}}, "tool": {"probe": {}}}}}
    });
    std::fs::write(&path, toml::to_string(&child).unwrap()).unwrap();
    test_model::storage_config_file(&path);
    let runner = runner_from_json(json!({"binary": proteus_binary(), "roles": [
        {"name":"editor", "description":"legacy", "config":path, "timeout_ms":30000},
        {"name":"worker", "description":"opt in", "config":path, "inherit_permission_mode":true, "timeout_ms":30000},
        {"name":"restricted", "description":"plan", "config":path, "args":["--plan"], "inherit_permission_mode":true, "timeout_ms":30000},
        {"name":"legacy-auto", "description":"auto", "config":path, "args":["--auto"], "inherit_permission_mode":true, "timeout_ms":30000}
    ]}));
    let prompts = Arc::new(Prompts::default());
    let mut ctx = test_runtime_context();
    ctx.execution.approval = prompts.clone();
    let mut previous = None;
    for (role, mode, resume, decision, expected, count) in [
        ("editor", FullAccess, false, "Ask", "normal:executed", 1),
        (
            "worker",
            FullAccess,
            false,
            "Ask",
            "full_access:executed",
            1,
        ),
        ("worker", Normal, true, "Ask", "normal:executed", 2),
        ("worker", FullAccess, true, "Deny", "full_access:blocked", 2),
        ("worker", Plan, false, "Ask", "plan:blocked", 2),
        ("worker", Auto, false, "Ask", "auto:blocked", 2),
        ("restricted", FullAccess, false, "Ask", "plan:blocked", 2),
        ("legacy-auto", FullAccess, false, "Ask", "auto:blocked", 2),
    ] {
        ctx.permission_mode = mode;
        let task = AgentTask::new("parent", workspace.path().into());
        let mut request = AgentControlRequest::new(role, decision, task);
        if resume {
            request = request.with_metadata(json!({"task_id":previous}));
        }
        let result = runner.run(request, ctx.clone()).await.unwrap();
        assert_eq!(result.summary, expected, "{role} {mode:?}");
        assert_eq!(prompts.0.load(Ordering::SeqCst), count);
        previous = Some(result.child_thread_id.unwrap().to_string());
    }
}

#[tokio::test]
async fn shipped_peers_read_public_docs_without_a_prompt_but_respect_restricted_modes() {
    use proteus_core::core::AppConfig;
    use std::path::Path;

    let home = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let profile = AppConfig::load(Some(&root.join("../../configs/config.toml")))
        .await
        .unwrap();
    let prompts = Arc::new(Prompts::default());
    let mut ctx = test_runtime_context();
    ctx.execution.approval = prompts.clone();
    for name in ["explore", "editor"] {
        let role = profile
            .agent_control
            .roles
            .iter()
            .find(|r| r.name == name)
            .unwrap();
        let child = AppConfig::load(Some(Path::new(&role.config)))
            .await
            .unwrap();
        // Exercise the real role policy and the stdio approval bridge. Only the
        // workflow and the Network tool are probes: no public request is sent.
        let path = home.path().join(format!("{name}.toml"));
        let config = json!({
            "modules": {"workflow": "probe", "policy": "codex_policy"},
            "module_config": {"policy": {"codex_policy": child.process_export_config("policy", "codex_policy").unwrap()}},
            "tools": {"enabled": ["web_fetch"]},
            "components": {
                "policy": {"command": test_model::reference_module(), "exports": {"policy": {"codex_policy": {}}}},
                "local": {"command": "python3", "args": ["-B", root.join("tests/fixtures/agent_permission_probe.py")],
                          "exports": {"workflow": {"probe": {}}, "tool": {"probe": {}}}}
            }
        });
        std::fs::write(&path, toml::to_string(&config).unwrap()).unwrap();
        test_model::storage_config_file(&path);
        let runner = runner_from_json(json!({"binary": proteus_binary(), "roles": [{
            "name":name, "description":"probe", "config":path, "timeout_ms":30000,
            "inherit_permission_mode":role.inherit_permission_mode
        }]}));
        let mut previous = None;
        for (mode, expected) in [
            (Normal, "normal:executed"),
            (Plan, "plan:blocked"),
            (Auto, "auto:blocked"),
            (FullAccess, "full_access:executed"),
            (Normal, "normal:executed"),
        ] {
            ctx.permission_mode = mode;
            let task = AgentTask::new("parent", workspace.path().into());
            let mut request = AgentControlRequest::new(name, "fetch", task);
            if let Some(id) = previous {
                request = request.with_metadata(json!({"task_id":id}));
            }
            let result = runner.run(request, ctx.clone()).await.unwrap();
            assert_eq!(result.summary, expected, "{name} {mode:?}");
            assert_eq!(prompts.0.load(Ordering::SeqCst), 0, "{name} {mode:?}");
            previous = Some(result.child_thread_id.unwrap().to_string());
        }
    }
}
