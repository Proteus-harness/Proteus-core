//! Translate the server's public selectors, never its credentials or profile.
use anyhow::{Context, Result, bail, ensure};
use proteus_contracts::app_protocol::{config::ConfigSummary, settings::SessionSettingControl};
use serde_json::{Value, json};
use std::collections::BTreeSet;

pub fn selection(config: &ConfigSummary) -> Value {
    let Some(model) = config.model.as_ref() else {
        return Value::Null;
    };
    json!({"providerID":model.provider,"id":model.name,
        "variant":config.reasoning.effort.as_deref().unwrap_or("default")})
}

pub fn models(config: &ConfigSummary) -> Vec<Value> {
    let mut rows = Vec::new();
    let mut seen = BTreeSet::new();
    let selected = selection(config);
    for row in &config.model_options {
        let current = selected["providerID"] == row.provider && selected["id"] == row.name;
        if (!row.hidden || current) && seen.insert((&row.provider, &row.name)) {
            let levels = if current && row.reasoning_efforts.is_empty() {
                &config.reasoning.effort_options
            } else {
                &row.reasoning_efforts
            };
            let mut levels = levels.clone();
            // Keep the actual choice selectable even when discovery returned a
            // smaller catalog. Otherwise the frontend normalizes it to Default.
            if current {
                include_current_effort(config, &mut levels);
            }
            rows.push(model(&row.provider, &row.name, &row.label, &levels));
        }
    }
    if let Some(active) = &config.model
        && !seen.contains(&(&active.provider, &active.name))
    {
        let mut levels = config.reasoning.effort_options.clone();
        include_current_effort(config, &mut levels);
        rows.insert(
            0,
            model(&active.provider, &active.name, &active.label, &levels),
        );
    }
    rows
}

fn include_current_effort(config: &ConfigSummary, levels: &mut Vec<String>) {
    if let Some(level) = &config.reasoning.effort
        && !levels.contains(level)
    {
        levels.push(level.clone());
    }
}

fn model(provider: &str, name: &str, label: &str, levels: &[String]) -> Value {
    let label = label
        .strip_prefix(provider)
        .and_then(|s| s.strip_prefix('/'))
        .unwrap_or(label);
    let variants: Vec<_> = levels
        .iter()
        .filter(|v| !v.is_empty() && *v != "default")
        .map(|value| json!({"id":value}))
        .collect();
    json!({"id":name,"modelID":name,"providerID":provider,
        "name":if label.is_empty(){name}else{label},"package":"proteus",
        "capabilities":{"input":["text"],"output":["text"],"tools":true},
        "status":"active","time":{"released":0},"enabled":true,
        "cost":[],"limit":{"context":0,"output":0},"variants":variants})
}

pub fn providers(rows: &[Value]) -> Vec<Value> {
    rows.iter().filter_map(|v|v["providerID"].as_str()).collect::<BTreeSet<_>>()
        .into_iter().map(|id|json!({"id":id,"name":id,"activation":"enabled","package":"proteus","settings":{}})).collect()
}

pub fn agent(config: &ConfigSummary) -> Value {
    let label = if config.profile.is_empty() {
        "Proteus"
    } else {
        &config.profile
    };
    json!({"id":"proteus","name":label,"description":"Профиль Proteus",
        "request":{"settings":{},"headers":{},"body":{}},"mode":"primary",
        "hidden":false,"permissions":[],"model":selection(config)})
}

/// The client posts the selection before each prompt, including when it has
/// not changed. Do not write preferences or reset someone's effort on a no-op.
pub async fn select(
    api: &crate::transport::Client,
    dir: &std::path::Path,
    mut cfg: ConfigSummary,
    requested: &Value,
) -> Result<ConfigSummary> {
    let provider = requested["providerID"].as_str().context("нет провайдера")?;
    let name = requested["id"].as_str().context("нет модели")?;
    let current = selection(&cfg);
    let changed = current["providerID"] != provider || current["id"] != name;
    // ModelRef is a complete selection. The native client omits the
    // optional variant when Ctrl+T cycles back to the provider default.
    let level = requested["variant"].as_str().unwrap_or("default");
    if !changed && level == current["variant"] {
        return Ok(cfg);
    }
    let catalog = if changed {
        api.scoped::<ConfigSummary>(dir, "/config").await?
    } else {
        cfg.clone()
    };
    let offered = models(&catalog)
        .into_iter()
        .find(|m| m["providerID"] == provider && m["id"] == name)
        .context("Модель недоступна в этом профиле")?;
    if level != "default" {
        ensure!(
            offered["variants"]
                .as_array()
                .is_some_and(|opts| opts.iter().any(|v| v["id"] == level)),
            "Уровень рассуждений не поддерживается моделью"
        );
    }
    if changed {
        cfg = api
            .setting(dir, "model", json!({"provider":provider,"model":name}))
            .await?;
    }
    if selection(&cfg)["variant"] != level {
        let setting = cfg
            .session_settings
            .iter()
            .find(|s| s.id == "reasoning_effort");
        if let Some(SessionSettingControl::Select { options, .. }) = setting.map(|s| &s.control) {
            let wanted = if level == "default" { "" } else { level };
            let value = options
                .iter()
                .find(|s| {
                    s.value.strip_prefix("effort:") == Some(wanted)
                        || (wanted.is_empty() && s.value == "_default")
                })
                .context("Уровень недоступен")?;
            cfg = api
                .setting(dir, "reasoning_effort", json!(value.value))
                .await?;
        } else if level != "default" {
            bail!("У модели нет настройки уровня рассуждений")
        }
    }
    Ok(cfg)
}

#[cfg(test)]
mod tests {
    use super::*;
    use proteus_contracts::app_protocol::config::{ConfigModel, ModelOption};
    #[test]
    fn configured_custom_effort_is_not_silently_cleared() {
        let mut cfg = ConfigSummary {
            model: Some(ConfigModel {
                provider: "test".into(),
                name: "one".into(),
                ..Default::default()
            }),
            ..Default::default()
        };
        cfg.reasoning.effort = Some("future".into());
        cfg.reasoning.effort_options = vec!["high".into()];
        assert_eq!(models(&cfg)[0]["variants"][1]["id"], "future");
        cfg.model_options = vec![ModelOption {
            provider: "test".into(),
            name: "one".into(),
            reasoning_efforts: vec!["low".into()],
            ..Default::default()
        }];
        assert_eq!(
            models(&cfg)[0]["variants"],
            json!([{"id":"low"},{"id":"future"}])
        );
    }

    #[test]
    fn only_current_and_visible_models_are_exported() {
        let mut config = ConfigSummary {
            config_path: Some("PRIVATE".into()),
            model: Some(ConfigModel {
                provider: "codex".into(),
                name: "one".into(),
                label: "codex/one".into(),
            }),
            model_options: vec![ModelOption {
                provider: "codex".into(),
                name: "other".into(),
                hidden: true,
                ..Default::default()
            }],
            ..Default::default()
        };
        config.reasoning.effort_options = vec!["high".into(), "persistent".into()];
        let list = models(&config);
        assert_eq!(list.len(), 1);
        assert_eq!(list[0]["name"], "one");
        assert_eq!(list[0]["variants"][1]["id"], "persistent");
        assert!(!json!(list).to_string().contains("PRIVATE"));
    }
}
