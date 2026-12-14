//! Translate the server's public selectors, never its credentials or profile.
use anyhow::{Context, Result, bail, ensure};
use proteus_contracts::app_protocol::{config::ConfigSummary, settings::SessionSettingControl};
use serde_json::{Value, json};
use std::{borrow::Cow, collections::BTreeSet};

pub fn selection(config: &ConfigSummary) -> Value {
    let Some(model) = config.model.as_ref() else {
        return Value::Null;
    };
    json!({"providerID":model.provider,"id":model.name,
        "variant":config.reasoning.effort.as_deref().unwrap_or("default")})
}

// Cache only the selector fields. Preflight and rendering use the same
// options without turning the frontend's JSON format into a lookup API.
pub struct Model {
    provider: String,
    id: String,
    name: String,
    variants: Vec<String>,
}

impl Model {
    pub fn current(&self, config: &ConfigSummary) -> bool {
        config
            .model
            .as_ref()
            .is_some_and(|m| m.provider == self.provider && m.name == self.id)
    }

    pub fn card(&self) -> Value {
        let variants = self
            .variants
            .iter()
            .map(|id| json!({"id":id}))
            .collect::<Vec<_>>();
        let mut card = json!({"id":self.id,"modelID":self.id,"providerID":self.provider,
            "name":self.name,"package":"proteus",
            "capabilities":{"input":["text"],"output":["text"],"tools":true},
            "status":"active","time":{"released":0},"enabled":true,
            "cost":[],"limit":{"context":0,"output":0},"variants":[]});
        card["variants"] = Value::Array(variants);
        card
    }
}

pub fn models(config: &ConfigSummary) -> Vec<Model> {
    let mut rows = Vec::new();
    let mut seen = BTreeSet::new();
    let selected = config.model.as_ref().map(|m| (&m.provider, &m.name));
    let model = |provider: &str, id: &str, label: &str, levels: &[String], current: bool| {
        let name = label
            .strip_prefix(provider)
            .and_then(|s| s.strip_prefix('/'))
            .unwrap_or(label);
        let levels = if current && levels.is_empty() {
            &config.reasoning.effort_options
        } else {
            levels
        };
        // Keep the configured effort even when discovery omitted it.
        let extra = config
            .reasoning
            .effort
            .iter()
            .filter(|effort| current && !levels.contains(effort));
        let variants = levels
            .iter()
            .chain(extra)
            .filter(|v| !v.is_empty() && *v != "default")
            .cloned()
            .collect();
        Model {
            provider: provider.to_owned(),
            id: id.to_owned(),
            name: if name.is_empty() { id } else { name }.to_owned(),
            variants,
        }
    };
    for row in &config.model_options {
        let key = (&row.provider, &row.name);
        let current = selected == Some(key);
        if (!row.hidden || current) && seen.insert(key) {
            rows.push(model(
                &row.provider,
                &row.name,
                &row.label,
                &row.reasoning_efforts,
                current,
            ));
        }
    }
    if let Some(active) = &config.model
        && !seen.contains(&(&active.provider, &active.name))
    {
        rows.insert(
            0,
            model(&active.provider, &active.name, &active.label, &[], true),
        );
    }
    rows
}

pub fn providers(rows: &[Model]) -> Vec<Value> {
    rows.iter().map(|v|&v.provider).collect::<BTreeSet<_>>()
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
    cfg: &mut Cow<'_, ConfigSummary>,
    requested: &Value,
) -> Result<()> {
    let provider = requested["providerID"].as_str().context("нет провайдера")?;
    let name = requested["id"].as_str().context("нет модели")?;
    let current = selection(cfg);
    let changed = current["providerID"] != provider || current["id"] != name;
    // ModelRef is a complete selection. The native client omits the
    // optional variant when Ctrl+T cycles back to the provider default.
    let level = requested["variant"].as_str().unwrap_or("default");
    if !changed && level == current["variant"] {
        return Ok(());
    }
    let rows = if changed {
        models(&api.scoped::<ConfigSummary>(dir, "/config").await?)
    } else {
        models(cfg)
    };
    let offered = rows
        .into_iter()
        .find(|m| m.provider == provider && m.id == name)
        .map(|m| m.variants)
        .context("Модель недоступна в этом профиле")?;
    if level != "default" {
        ensure!(
            offered.iter().any(|id| id == level),
            "Уровень рассуждений не поддерживается моделью"
        );
    }
    if changed {
        *cfg = Cow::Owned(
            api.setting(dir, "model", json!({"provider":provider,"model":name}))
                .await?,
        );
    }
    if selection(cfg)["variant"] != level {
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
            *cfg = Cow::Owned(
                api.setting(dir, "reasoning_effort", json!(value.value))
                    .await?,
            );
        } else if level != "default" {
            bail!("У модели нет настройки уровня рассуждений")
        }
    }
    Ok(())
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
        assert_eq!(models(&cfg)[0].card()["variants"][1]["id"], "future");
        cfg.model_options = vec![ModelOption {
            provider: "test".into(),
            name: "one".into(),
            reasoning_efforts: vec!["low".into()],
            ..Default::default()
        }];
        assert_eq!(
            models(&cfg)[0].card()["variants"],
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
        let list: Vec<_> = models(&config).iter().map(Model::card).collect();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0]["name"], "one");
        assert_eq!(list[0]["variants"][1]["id"], "persistent");
        assert!(!json!(list).to_string().contains("PRIVATE"));
    }
}
