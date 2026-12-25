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
