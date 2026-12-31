//! Переносимые рабочие profiles и фактические facade дочерних ролей.
use super::*;
use proteus_core::core::AgentControlRuntime;

#[tokio::test]
async fn standalone_reference_profiles_share_go_without_replacing_native_behavior_slots() {
    let root = workspace_root();
    for (name, workflow, context, tools) in [
        (
            "codex.config.toml",
            "coding.codex_loop",
            "codex_context",
            vec![
                "exec_command",
                "write_stdin",
                "apply_patch",
                "update_plan",
                "request_user_input",
            ],
        ),
        (
            "pi.config.toml",
            "pi_loop",
            "pi_context",
            vec!["read", "bash", "edit", "write"],
        ),
        (
            "opencode.config.toml",
            "opencode_loop",
            "opencode_context",
            vec!["read", "write", "edit", "patch", "shell", "glob", "grep"],
        ),
    ] {
        let moved = tempfile::tempdir().unwrap();
        let path = moved.path().join(name);
        std::fs::copy(root.join("configs").join(name), &path).unwrap();
        let config = AppConfig::load(Some(&path)).await.unwrap();
        assert_eq!(config.active_provider.as_deref(), Some("cheap"));
        assert_eq!(config.providers.len(), 1);
        assert_eq!(config.providers["cheap"].provider, "opencode");
        assert_eq!(config.providers["cheap"].model, "deepseek-v4.1-flash");
        assert_eq!(
            config.providers["cheap"].reasoning.effort.as_deref(),
            Some("high")
        );
        assert_eq!(
            config.process_export_config("model", "opencode").unwrap()["provider"],
            "opencode-go"
        );
        assert_eq!(
            config.process_export_config("model", "opencode").unwrap()["implementation"],
            "opencode_go"
        );
        assert_eq!(config.modules.workflow.as_deref(), Some(workflow));
        assert_eq!(config.modules.context.as_deref(), Some(context));
        assert_eq!(config.tools.enabled, tools);
        let catalog = ModuleCatalog::from_config(&config).unwrap();
        assert!(
            catalog
                .manifest(proteus_contracts::domain::ModuleKind::Model, "opencode")
                .is_some()
        );
        if name == "pi.config.toml" {
            assert_eq!(
                config.process_export_config("workflow", "pi_loop").unwrap()["catalog_provider"],
                "opencode-go"
            );
            assert_eq!(
                config.process_export_config("hook", "pi_compact").unwrap()["catalog_provider"],
                "opencode-go"
            );
        }
        // Alias and effort selection must not pick another workflow/tool catalog.
        let changed = std::fs::read_to_string(&path)
            .unwrap()
            .replace("\"cheap\"", "\"economy\"")
            .replace("models.cheap", "models.economy")
            .replace("effort = \"high\"", "effort = \"max\"");
        std::fs::write(&path, changed).unwrap();
        let rebound = AppConfig::load(Some(&path)).await.unwrap();
        assert_eq!(
            rebound.providers["economy"].reasoning.effort.as_deref(),
            Some("max")
        );
        assert_eq!(
            behavior_without_model_or_labels(&config),
            behavior_without_model_or_labels(&rebound)
        );
        assert_eq!(std::fs::read_dir(moved.path()).unwrap().count(), 1);
    }
}

#[tokio::test]
async fn collaboration_and_worktree_task_profiles_advertise_only_supported_roles() {
    use proteus_contracts::contracts::{AgentIsolation, ToolRegistry};
    let root = workspace_root();
    let collaboration = AppConfig::load(Some(&root.join("configs/codex.config.toml")))
        .await
        .unwrap();
    let mut tools = ToolRegistry::new();
    AgentControlRuntime::from_config(&collaboration.agent_control)
        .unwrap()
        .register_tools(&mut tools, 1000)
        .unwrap();
    assert_eq!(collaboration.agent_control.roles.len(), 1);
    assert_eq!(
        tools.get("spawn_agent").unwrap().spec().input_schema["properties"]["agent_type"]["enum"],
        serde_json::json!(["explore"])
    );
    assert!(tools.get("task").is_none());
    let explore = &collaboration.agent_control.roles[0];
    assert!(explore.model.is_none(), "explore inherits the parent model");
    let child = AppConfig::load(Some(Path::new(&explore.config)))
        .await
        .unwrap();
    assert_eq!(child.providers["cheap"].model, "deepseek-v4.1-flash");
    assert_eq!(
        child.modules.hooks,
        ["codex_compact", "codex_base_instructions"]
    );
    assert!(child.instructions.iter().all(|instruction| {
        instruction.priority == 110 && instruction.file.is_none() && instruction.text.is_some()
    }));

    let moved = tempfile::tempdir().unwrap();
    let path = moved.path().join("codex-task.toml");
    std::fs::copy(root.join("configs/codex-task.config.toml"), &path).unwrap();
    let task = AppConfig::load(Some(&path)).await.unwrap();
    let runtime = AgentControlRuntime::from_config(&task.agent_control).unwrap();
    let profiles = runtime.service().unwrap().profiles();
    let coder = profiles.iter().find(|role| role.name == "coder").unwrap();
    assert_eq!(coder.isolation, AgentIsolation::Worktree);
    assert!(!coder.parallel_safe);
    let mut tools = ToolRegistry::new();
    runtime.register_tools(&mut tools, 1000).unwrap();
    assert!(tools.get("task").is_some());
    assert!(tools.get("spawn_agent").is_none());
    for role in &task.agent_control.roles {
        assert!(role.model.is_none());
        let child = AppConfig::load(Some(Path::new(&role.config)))
            .await
            .unwrap();
        assert_eq!(child.modules.hooks, task.modules.hooks);
        assert!(child.agent_control.roles.is_empty());
        if role.name == "coder" {
            assert_eq!(child.tools.enabled, task.tools.enabled);
            assert_eq!(
                child
                    .process_export_config("policy", "codex_policy")
                    .unwrap(),
                task.process_export_config("policy", "codex_policy")
                    .unwrap()
            );
        }
    }
}

#[tokio::test]
async fn standalone_default_moves_as_one_file_and_preserves_root_and_peer_behaviors() {
    let root = workspace_root();
    let moved = tempfile::tempdir().unwrap();
    let path = moved.path().join("agent.toml");
    std::fs::copy(root.join("configs/config.toml"), &path).unwrap();
    let config = AppConfig::load(Some(&path)).await.unwrap();
    let baseline = AppConfig::load(Some(&root.join("configs/config.toml")))
        .await
        .unwrap();
    assert_eq!(
        behavior_without_model_or_labels(&config),
        behavior_without_model_or_labels(&baseline)
    );
    assert_eq!(config.profile.name, baseline.profile.name);
    assert_eq!(config.active_provider, baseline.active_provider);
    assert_eq!(
        serde_json::to_value(&config.providers).unwrap(),
        serde_json::to_value(&baseline.providers).unwrap()
    );
    assert_eq!(
        config.agent_control.roles.len(),
        baseline.agent_control.roles.len()
    );
    for role in &config.agent_control.roles {
        let reference = Path::new(&role.config);
        assert_eq!(proteus_core::core::physical_config_path(reference), path);
        let child = AppConfig::load(Some(reference)).await.unwrap();
        let source_role = baseline
            .agent_control
            .roles
            .iter()
            .find(|source_role| source_role.name == role.name)
            .unwrap();
        let source_child = AppConfig::load(Some(Path::new(&source_role.config)))
            .await
            .unwrap();
        assert_eq!(
            behavior_without_model_or_labels(&child),
            behavior_without_model_or_labels(&source_child),
            "{} behavior",
            role.name
        );
        assert_eq!(child.profile.name, source_child.profile.name);
        assert_eq!(child.active_provider, source_child.active_provider);
        assert_eq!(
            serde_json::to_value(&child.providers).unwrap(),
            serde_json::to_value(&source_child.providers).unwrap()
        );
        assert_eq!(
            serde_json::to_value(&role.model).unwrap(),
            serde_json::to_value(&source_role.model).unwrap(),
            "{} model inheritance",
            role.name
        );
    }
    assert_eq!(std::fs::read_dir(moved.path()).unwrap().count(), 1);
}

#[tokio::test]
async fn default_uses_bash_and_request_only_working_memory_with_read_only_recall() {
    let profile = AppConfig::load(Some(&workspace_root().join("configs/config.toml")))
        .await
        .unwrap();
    assert_eq!(profile.active_provider.as_deref(), Some("chatgpt"));
    assert_eq!(profile.providers["chatgpt"].model, "gpt-6.3-astra");
    assert_eq!(profile.modules.hooks, ["working_context"]);
    assert_eq!(
        serde_json::to_value(&profile.modules.hook_events).unwrap(),
        serde_json::json!({"working_context":["before_context","before_model"]})
    );
    assert_eq!(
        profile.tools.enabled,
        [
            "exec_command",
            "write_stdin",
            "code_mode",
            "skill",
            "request_user_input",
            "web_fetch"
        ]
    );
    assert_eq!(
        profile
            .process_export_config("tool", "shell_tools")
            .unwrap()["managed_context"],
        true
    );
    assert_eq!(
        profile
            .process_export_config("workflow", "coding.codex_loop")
            .unwrap()["manual_compact"],
        true
    );
    assert_eq!(
        profile.commands["compact"]
            .prompt
            .replace("$ARGUMENTS", "")
            .trim(),
        "/compact"
    );
    assert_eq!(profile.instructions.len(), 1);
    let prompt = profile.instructions[0].text.as_deref().unwrap();
    assert!(prompt.contains("$PROTEUS_MEMORY") && prompt.contains("$PROTEUS_ARCHIVES"));
    assert!(prompt.contains("Do not poll") && !prompt.contains("meter.json"));
    assert!(
        prompt.contains("milestone or budget reminder")
            && prompt.contains("You decide when to prune")
    );
    assert!(prompt.contains("$PROTEUS_CONTEXT/index.jsonl") && prompt.contains("one batch"));
    let role = profile
        .agent_control
        .roles
        .iter()
        .find(|r| r.name == "explore")
        .unwrap();
    let child = AppConfig::load(Some(Path::new(&role.config)))
        .await
        .unwrap();
    assert_eq!(
        child.process_export_config("tool", "rg_search").unwrap()["project_archive"],
        true
    );
    assert!(child.tools.enabled.iter().any(|tool| tool == "search"));
    ModuleCatalog::from_config(&child).unwrap();
    assert!(child.tools.enabled.iter().any(|tool| tool == "web_fetch"));
    assert_eq!(child.components["web-fetch"].exports().count(), 1);
    assert_eq!(
        serde_json::to_value(&child.tools.owners["web_fetch"]).unwrap(),
        serde_json::to_value(&profile.tools.owners["web_fetch"]).unwrap()
    );
    let policy = child
        .process_export_config("policy", "codex_policy")
        .unwrap();
    assert!(policy.get("ask_before").is_none());
    assert!(
        policy["allow"]
            .as_array()
            .unwrap()
            .iter()
            .any(|name| name == "web_fetch")
    );
    assert!(child.tools.enabled.iter().all(|tool| !matches!(
        tool.as_str(),
        "exec_command" | "shell" | "write_file" | "apply_patch"
    )));
}

#[tokio::test]
async fn default_editor_has_the_root_working_tools_but_not_its_delegation() {
    use proteus_contracts::contracts::ToolRegistry;
    let root = AppConfig::load(Some(&workspace_root().join("configs/config.toml")))
        .await
        .unwrap();
    let mut tools = ToolRegistry::new();
    AgentControlRuntime::from_config(&root.agent_control)
        .unwrap()
        .register_tools(&mut tools, 1000)
        .unwrap();
    let types =
        &tools.get("spawn_agent").unwrap().spec().input_schema["properties"]["agent_type"]["enum"];
    assert_eq!(types, &serde_json::json!(["explore", "editor"]));
    for role in &root.agent_control.roles {
        assert!(role.inherit_permission_mode, "{}", role.name);
    }
    let role = root
        .agent_control
        .roles
        .iter()
        .find(|r| r.name == "editor")
        .unwrap();
    assert!(role.model.is_none() && !role.parallel_safe && role.isolation.is_none());
    assert_eq!(role.max_processes, Some(1));
    let child = AppConfig::load(Some(Path::new(&role.config)))
        .await
        .unwrap();
    ModuleCatalog::from_config(&child).unwrap();
    let child_value = serde_json::to_value(&child).unwrap();
    let root_value = serde_json::to_value(&root).unwrap();
    for key in [
        "providers",
        "active_provider",
        "tools",
        "permissions",
        "modules",
    ] {
        assert_eq!(child_value[key], root_value[key], "{key}");
    }
    for (slot, id) in [
        ("tool", "shell_tools"),
        ("hook", "working_context"),
        ("workflow", "coding.codex_loop"),
        ("context", "codex_context"),
    ] {
        assert_eq!(
            child.process_export_config(slot, id).unwrap(),
            root.process_export_config(slot, id).unwrap()
        );
    }
    // The editor differs from the root only on public page reads. In
    // particular, commands and permission requests still require approval.
    let mut expected = root
        .process_export_config("policy", "codex_policy")
        .unwrap();
    expected["ask_before"]
        .as_array_mut()
        .unwrap()
        .retain(|v| v != "web_fetch");
    expected["allow"]
        .as_array_mut()
        .unwrap()
        .push("web_fetch".into());
    assert_eq!(
        child
            .process_export_config("policy", "codex_policy")
            .unwrap(),
        expected
    );
    assert!(child.agent_control.roles.is_empty());
    assert_eq!(child_value["agent_control"]["surface"], "none");
    assert_eq!(child.instructions[0].text, root.instructions[0].text);
}

#[tokio::test]
async fn saved_roles_replace_the_shipped_editor_without_implicit_permission_inheritance() {
    let dir = tempfile::tempdir().unwrap();
    let shipped = workspace_root().join("configs/config.toml");
    let path = dir.path().join("saved.toml");
    let mut saved: toml::Value =
        toml::from_str(&std::fs::read_to_string(&shipped).unwrap()).unwrap();
    let roles = saved["agent_control"]["roles"].as_array_mut().unwrap();
    for role in roles.iter_mut() {
        role.as_table_mut()
            .unwrap()
            .remove("inherit_permission_mode");
    }
    let overlay = serde_json::json!({"include": [shipped], "agent_control": {"roles": roles}});
    std::fs::write(&path, toml::to_string(&overlay).unwrap()).unwrap();
    let config = AppConfig::load(Some(&path)).await.unwrap();
    assert_eq!(
        config.agent_control.shared_editor.as_deref(),
        Some("editor")
    );
    assert_eq!(config.agent_control.roles.len(), 2);
    for role in &config.agent_control.roles {
        assert!(!role.inherit_permission_mode);
        assert!(
            serde_json::to_value(role)
                .unwrap()
                .get("inherit_permission_mode")
                .is_none()
        );
    }
}
