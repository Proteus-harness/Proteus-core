use std::path::{Path, PathBuf};

use super::{
    loading::{
        config_name_ref, default_config_dir, default_config_path_from_env,
        expand_user_path_with_home, resolve_config_name_path,
    },
    *,
};

#[tokio::test]
async fn profile_schema_version_is_checked_per_file_before_merge() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("main.toml");
    let included = dir.path().join("base.json");
    std::fs::write(&root, "schema_version = 1\ninclude = 'base.json'\n").unwrap();
    for version in ["2", "0", "-1", "1.0", "null", r#""1""#, "false"] {
        std::fs::write(&included, format!(r#"{{"schema_version":{version}}}"#)).unwrap();
        let error = AppConfig::load(Some(&root)).await.unwrap_err();
        let message = format!("{error:#}");
        assert!(
            message.contains("schema_version") && message.contains("base.json"),
            "{message}"
        );
    }

    std::fs::write(
        &included,
        r#"{"schema_version":1,"permissions":{"mode":"plan"}}"#,
    )
    .unwrap();
    let config = AppConfig::load(Some(&root)).await.unwrap();
    assert_eq!(config.permissions.mode, PermissionMode::Plan);
    assert!(
        serde_json::to_value(config)
            .unwrap()
            .get("schema_version")
            .is_none()
    );
}

#[cfg(unix)]
#[tokio::test]
async fn profile_load_keeps_symlink_format_and_include_error_order() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("profile.toml");
    let alias = dir.path().join("profile.json");
    let same_format = dir.path().join("alias.toml");
    std::os::unix::fs::symlink(&root, &alias).unwrap();
    std::os::unix::fs::symlink(&root, &same_format).unwrap();

    std::fs::write(&root, "include = 'missing.toml'\n").unwrap();
    let error = AppConfig::load(Some(&alias)).await.unwrap_err();
    assert!(format!("{error:#}").contains("failed to include config"));

    std::fs::write(&root, "[permissions]\nmode = 'plan'\n").unwrap();
    let config = AppConfig::load(Some(&same_format)).await.unwrap();
    assert_eq!(config.permissions.mode, PermissionMode::Plan);
    let error = AppConfig::load(Some(&alias)).await.unwrap_err();
    assert!(format!("{error:#}").contains("failed to parse JSON config"));
}

#[test]
fn process_environment_config_is_flat_and_defaults_to_empty() {
    let server = serde_json::from_value::<ConfiguredMcpServerConfig>(serde_json::json!({
        "name": "docs",
        "command": "node",
        "env_allowlist": ["DOCS_TOKEN"],
        "env": { "MCP_MODE": "isolated" }
    }))
    .expect("MCP server environment config");
    assert_eq!(server.environment.env_allowlist, ["DOCS_TOKEN"]);
    assert_eq!(server.environment.env["MCP_MODE"], "isolated");

    let server = serde_json::from_value::<ConfiguredMcpServerConfig>(serde_json::json!({
        "name": "docs", "command": "node"
    }))
    .expect("MCP server environment defaults");
    assert!(server.environment.env_allowlist.is_empty());
    assert!(server.environment.env.is_empty());
}

#[test]
fn modules_config_iter_and_set_cover_all_selectable_slots() {
    let mut modules = ModulesConfig::default();
    assert!(modules.iter().next().is_none());

    let slots = ["session_storage", "workflow", "context", "policy"];

    for (index, slot) in slots.iter().enumerate() {
        assert!(modules.set_by_slot_id(slot, format!("module-{index}")));
    }
    for slot in ["model", "tool", "hook", "hooks", "unknown"] {
        assert!(!modules.set_by_slot_id(slot, "ignored".to_owned()));
    }

    assert_eq!(modules.iter().count(), slots.len());
    for (index, (kind, id)) in modules.iter().enumerate() {
        assert_eq!(kind.as_str(), slots[index]);
        assert_eq!(id, format!("module-{index}"));
    }
}

#[test]
fn agent_control_surface_defaults_to_task_and_rejects_unknown_values() {
    let default = AppConfig::default();
    assert_eq!(default.agent_control.surface, AgentControlSurface::Task);

    let collaboration = serde_json::from_value::<AppConfig>(serde_json::json!({
        "active_provider": "fake",
        "providers": { "fake": {} },
        "agent_control": { "surface": "collaboration" }
    }))
    .expect("collaboration config");
    assert_eq!(
        collaboration.agent_control.surface,
        AgentControlSurface::Collaboration
    );

    assert!(
        serde_json::from_value::<AppConfig>(serde_json::json!({
            "active_provider": "fake",
            "providers": { "fake": {} },
            "agent_control": { "surface": "both" }
        }))
        .is_err()
    );
}

#[test]
fn app_config_supports_model_free_selection_and_rejects_unknown_fields() {
    let config: AppConfig =
        serde_json::from_value(serde_json::json!({"providers": { "unused": {} }})).unwrap();
    assert!(config.selected_model_config().unwrap().is_none());
    assert!(config.active_model_config().is_err());

    let error = serde_json::from_value::<AppConfig>(serde_json::json!({
        "active_provider": "fake",
        "providers": { "fake": {} },
        "model": {}
    }))
    .expect_err("direct model config was removed");
    assert!(error.to_string().contains("unknown field `model`"));

    let mut config = AppConfig::default();
    config.active_provider = Some(String::new());
    let error = config
        .active_model_config()
        .expect_err("empty provider id must be rejected");
    assert!(error.to_string().contains("must not be empty"));

    config.active_provider = Some("missing".to_owned());
    let error = config
        .active_model_config()
        .expect_err("unknown provider id must be rejected");
    assert!(error.to_string().contains("is not defined in providers"));
}

#[test]
fn display_preferences_are_not_agent_config() {
    let mut value = serde_json::to_value(AppConfig::default()).unwrap();
    assert!(value.get("web").is_none());
    value["web"] = serde_json::json!({"tool_cards_collapsed": true});
    let error = serde_json::from_value::<AppConfig>(value).unwrap_err();
    assert!(error.to_string().contains("unknown field `web`"), "{error}");
    let error = toml::from_str::<AppConfig>("active_provider = 'fake'\n[providers.fake]\nprovider = 'fake'\nmodel = 'fake'\n[web]\ntool_cards_collapsed = true").unwrap_err();
    assert!(error.to_string().contains("unknown field `web`"), "{error}");
}

#[test]
fn tools_config_rejects_unknown_fields() {
    let error =
        serde_json::from_value::<AppConfig>(serde_json::json!({"tools": {"unexpected": []}}))
            .expect_err("unknown tools field must be rejected");
    assert!(
        error.to_string().contains("unknown field `unexpected`"),
        "{error}"
    );
    let error = toml::from_str::<AppConfig>("[tools]\nunexpected = []")
        .expect_err("unknown TOML tools field must be rejected");
    assert!(
        error.to_string().contains("unknown field `unexpected`"),
        "{error}"
    );
}

#[test]
fn config_name_ref_accepts_simple_names_only() {
    assert_eq!(config_name_ref(Path::new("codex")), Some("codex"));
    assert_eq!(config_name_ref(Path::new("dev-slim")), Some("dev-slim"));
    assert_eq!(config_name_ref(Path::new("codex.config.toml")), None);
    assert_eq!(config_name_ref(Path::new("./codex")), None);
    assert_eq!(config_name_ref(Path::new("configs/codex")), None);
    assert_eq!(config_name_ref(Path::new("/tmp/codex")), None);
    assert_eq!(config_name_ref(Path::new(".")), None);
    assert_eq!(config_name_ref(Path::new("..")), None);
    assert_eq!(config_name_ref(Path::new("codex\\config")), None);
}

#[test]
fn default_config_path_preserves_explicit_overrides_and_home_precedence() {
    let mut values = std::collections::BTreeMap::from([
        ("PROTEUS_CONFIG_PATH", "/explicit/profile.toml"),
        ("PROTEUS_CONFIG_HOME", "/custom-config"),
        ("HOME", "/home/fixture"),
        ("XDG_CONFIG_HOME", "/xdg-config"),
    ]);
    for (key, expected) in [
        ("PROTEUS_CONFIG_PATH", "/explicit/profile.toml"),
        ("PROTEUS_CONFIG_HOME", "/custom-config/configs/config.toml"),
        (
            "HOME",
            "/home/fixture/.config/Proteus-harness/configs/config.toml",
        ),
        (
            "XDG_CONFIG_HOME",
            "/xdg-config/Proteus-harness/configs/config.toml",
        ),
    ] {
        assert_eq!(
            default_config_path_from_env(|key| {
                values
                    .get(key)
                    .map(|value| std::ffi::OsString::from(*value))
            }),
            Some(PathBuf::from(expected)),
        );
        values.remove(key);
    }
    assert_eq!(default_config_path_from_env(|_| None), None);
}

#[test]
fn named_config_destination_uses_default_config_dir() {
    let expected = default_config_dir()
        .map(|dir| dir.join("codex.config.toml"))
        .unwrap_or_else(|| PathBuf::from("codex.config.toml"));
    assert_eq!(
        AppConfig::named_config_destination_path(Path::new("codex")),
        Some(expected)
    );
    let expected_dev_slim = default_config_dir()
        .map(|dir| dir.join("dev-slim.config.toml"))
        .unwrap_or_else(|| PathBuf::from("dev-slim.config.toml"));
    assert_eq!(
        AppConfig::named_config_destination_path(Path::new("dev-slim")),
        Some(expected_dev_slim)
    );
}

#[tokio::test]
async fn load_resolves_instruction_files_relative_to_config_dir() {
    let dir = tempfile::tempdir().expect("config dir");
    std::fs::create_dir_all(dir.path().join("prompts")).expect("prompts dir");
    std::fs::write(
        dir.path().join("prompts/base.md"),
        "You are a coding agent.",
    )
    .expect("prompt file");
    let config_path = dir.path().join("test.config.toml");
    std::fs::write(
        &config_path,
        r#"
active_provider = "fake"

[providers.fake]

[[instructions]]
kind = "System"
file = "prompts/base.md"
priority = 100

[[instructions]]
kind = "Developer"
text = "inline text"
priority = 90
"#,
    )
    .expect("config file");

    let config = AppConfig::load(Some(&config_path)).await.expect("load");
    let blocks = config.instruction_blocks();
    assert_eq!(blocks.len(), 2);
    assert_eq!(blocks[0].text, "You are a coding agent.");
    assert_eq!(blocks[0].priority, 100);
    assert_eq!(blocks[1].text, "inline text");
}

#[tokio::test]
async fn load_fails_for_missing_instruction_file() {
    let dir = tempfile::tempdir().expect("config dir");
    let config_path = dir.path().join("test.config.toml");
    std::fs::write(
        &config_path,
        r#"
active_provider = "fake"

[providers.fake]

[[instructions]]
kind = "System"
file = "prompts/missing.md"
priority = 100
"#,
    )
    .expect("config file");

    let error = AppConfig::load(Some(&config_path))
        .await
        .expect_err("missing instructions file");
    assert!(
        format!("{error:#}").contains("failed to read instructions file"),
        "{error:#}"
    );
}

#[tokio::test]
async fn load_fails_when_instruction_sets_text_and_file() {
    let dir = tempfile::tempdir().expect("config dir");
    let config_path = dir.path().join("test.config.toml");
    std::fs::write(
        &config_path,
        r#"
active_provider = "fake"

[providers.fake]

[[instructions]]
kind = "System"
text = "inline"
file = "prompts/base.md"
priority = 100
"#,
    )
    .expect("config file");

    let error = AppConfig::load(Some(&config_path))
        .await
        .expect_err("conflicting instruction source");
    assert!(
        format!("{error:#}").contains("either text or file"),
        "{error:#}"
    );
}

#[tokio::test]
async fn load_rejects_unknown_module_key() {
    let dir = tempfile::tempdir().expect("config dir");
    let config_path = dir.path().join("invalid.config.toml");
    std::fs::write(
        &config_path,
        r#"
[modules]
memory_policy = "carry_forward"
"#,
    )
    .expect("invalid config");

    let error = AppConfig::load(Some(&config_path))
        .await
        .expect_err("unknown module key");
    let message = format!("{error:#}");
    assert!(
        message.contains("unknown field `memory_policy`"),
        "{message}"
    );
}

#[tokio::test]
async fn load_rejects_unknown_module_config_slot() {
    let dir = tempfile::tempdir().expect("config dir");
    let config_path = dir.path().join("invalid.config.toml");
    std::fs::write(
        &config_path,
        r#"
active_provider = "fake"

[providers.fake]

[module_config.memory_policy.carry_forward]
"#,
    )
    .expect("invalid config");

    let error = AppConfig::load(Some(&config_path))
        .await
        .expect_err("unknown module_config slot");
    assert!(
        error
            .to_string()
            .contains("unknown module_config slot \"memory_policy\"")
    );
}

#[tokio::test]
async fn load_accepts_module_config_for_ordered_component_exports() {
    let dir = tempfile::tempdir().expect("config dir");
    let config_path = dir.path().join("ordered.config.toml");
    std::fs::write(
        &config_path,
        r#"
active_provider = "fake"

[providers.fake]

[components.custom]
command = "worker"

[components.custom.exports.tool.custom_tools]

[components.custom.exports.context_provider.custom_context]

[module_config.tool.custom_tools]
mode = "strict"

[module_config.context_provider.custom_context]
roots = ["docs"]
"#,
    )
    .expect("ordered config");

    let config = AppConfig::load(Some(&config_path))
        .await
        .expect("ordered component export config");
    assert_eq!(
        config
            .process_export_config("tool", "custom_tools")
            .expect("tool config")["mode"],
        "strict"
    );
    assert_eq!(
        config
            .process_export_config("context_provider", "custom_context")
            .expect("context provider config")["roots"],
        serde_json::json!(["docs"])
    );
}

#[tokio::test]
async fn load_rejects_unknown_provider_profile_field() {
    let dir = tempfile::tempdir().expect("config dir");
    let config_path = dir.path().join("invalid.config.toml");
    std::fs::write(
        &config_path,
        r#"
active_provider = "local"

[providers.local]
kind = "openai"
model = "test-model"
"#,
    )
    .expect("invalid config");

    let error = AppConfig::load(Some(&config_path))
        .await
        .expect_err("unknown provider profile field");
    assert!(
        format!("{error:#}").contains("unknown field `kind`"),
        "{error:#}"
    );
}

#[test]
fn expand_user_path_supports_home_shorthands() {
    let home = std::ffi::OsStr::new("/home/tester");
    assert_eq!(
        expand_user_path_with_home(Path::new("~/secrets/openai.json"), Some(home)),
        PathBuf::from("/home/tester/secrets/openai.json")
    );
    assert_eq!(
        expand_user_path_with_home(Path::new("$HOME/secrets/openai.json"), Some(home)),
        PathBuf::from("/home/tester/secrets/openai.json")
    );
    assert_eq!(
        expand_user_path_with_home(Path::new("${HOME}/secrets/openai.json"), Some(home)),
        PathBuf::from("/home/tester/secrets/openai.json")
    );
    assert_eq!(
        expand_user_path_with_home(Path::new("/opt/static"), Some(home)),
        PathBuf::from("/opt/static")
    );
}

#[tokio::test]
async fn resolve_config_name_path_uses_named_toml() {
    let config_dir = tempfile::tempdir().expect("config dir");
    std::fs::write(config_dir.path().join("dev-slim.config.json"), "{}").expect("config json");
    let home_config = config_dir.path().join("dev-slim.config.toml");
    std::fs::write(&home_config, "home").expect("home toml");

    assert_eq!(
        resolve_config_name_path("dev-slim", Some(config_dir.path()))
            .await
            .expect("resolved config"),
        home_config
    );
}

#[tokio::test]
async fn resolve_config_name_path_errors_without_default_toml() {
    let config_dir = tempfile::tempdir().expect("config dir");
    std::fs::write(config_dir.path().join("dev-slim.config.json"), "{}").expect("config json");

    let error = resolve_config_name_path("dev-slim", Some(config_dir.path()))
        .await
        .expect_err("missing strict named config");
    let message = error.to_string();

    assert!(message.contains("config name 'dev-slim' was not found"));
    assert!(message.contains("dev-slim.config.toml"));
    assert!(!message.contains("dev-slim.config.json"));
}

#[tokio::test]
async fn resolve_config_name_path_reports_no_candidates_without_default_dir() {
    let error = resolve_config_name_path("dev-slim", None)
        .await
        .expect_err("missing config dir");
    let message = error.to_string();

    assert!(message.contains("config name 'dev-slim' was not found"));
    assert!(message.contains("no config candidates were available"));
}
