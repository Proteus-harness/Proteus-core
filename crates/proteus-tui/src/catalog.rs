//! Translate the server's public selectors, never its credentials or profile.
use anyhow::{Context, Result, bail, ensure};
use proteus_contracts::app_protocol::{
    config::{ConfigSummary, ModelOption},
    settings::SessionSettingControl,
};
use serde_json::{Value, json};
use std::{borrow::Cow, collections::BTreeSet};

fn current(config: &ConfigSummary, provider: &str, name: &str) -> bool {
    config
        .model
        .as_ref()
        .is_some_and(|m| m.provider == provider && m.name == name)
}

fn variant(config: &ConfigSummary) -> Option<&str> {
    config
        .model
        .as_ref()
        .map(|_| config.reasoning.effort.as_deref().unwrap_or("default"))
}

pub fn selection(config: &ConfigSummary) -> Value {
    let Some(model) = config.model.as_ref() else {
        return Value::Null;
    };
    json!({"providerID":model.provider,"id":model.name,
        "variant":variant(config)})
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
        current(config, &self.provider, &self.id)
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

fn visible(config: &ConfigSummary) -> impl Iterator<Item = (&ModelOption, bool)> {
    config.model_options.iter().filter_map(|row| {
        let selected = current(config, &row.provider, &row.name);
        (!row.hidden || selected).then_some((row, selected))
    })
}

fn variants<'a>(
    config: &'a ConfigSummary,
    levels: &'a [String],
    current: bool,
) -> impl Iterator<Item = &'a String> {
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
        .filter(move |effort| current && !levels.contains(effort));
    levels
        .iter()
        .chain(extra)
        .filter(|v| !v.is_empty() && *v != "default")
}

// The picker needs all labels. A preflight only needs the first visible
// match and its levels, or the active model omitted by discovery.
fn preflight(config: &ConfigSummary, provider: &str, name: &str, level: &str) -> Result<()> {
    let (levels, active) = visible(config)
        .find(|(row, _)| row.provider == provider && row.name == name)
        .map(|(row, active)| (row.reasoning_efforts.as_slice(), active))
        .or_else(|| current(config, provider, name).then_some((&[][..], true)))
        .context("Модель недоступна в этом профиле")?;
    ensure!(
        level == "default" || variants(config, levels, active).any(|id| id == level),
        "Уровень рассуждений не поддерживается моделью"
    );
    Ok(())
}

pub fn models(config: &ConfigSummary) -> Vec<Model> {
    let mut rows = Vec::new();
    let mut seen = BTreeSet::new();
    let model = |provider: &str, id: &str, label: &str, levels: &[String], current: bool| {
        let name = label
            .strip_prefix(provider)
            .and_then(|s| s.strip_prefix('/'))
            .unwrap_or(label);
        let variants = variants(config, levels, current).cloned().collect();
        Model {
            provider: provider.to_owned(),
            id: id.to_owned(),
            name: if name.is_empty() { id } else { name }.to_owned(),
            variants,
        }
    };
    for (row, current) in visible(config) {
        if seen.insert((&row.provider, &row.name)) {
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
    let changed = !current(cfg, provider, name);
    // ModelRef is a complete selection. The native client omits the
    // optional variant when Ctrl+T cycles back to the provider default.
    let level = requested["variant"].as_str().unwrap_or("default");
    if !changed && variant(cfg) == Some(level) {
        return Ok(());
    }
    if changed {
        preflight(
            &api.scoped::<ConfigSummary>(dir, "/config").await?,
            provider,
            name,
            level,
        )?;
        *cfg = Cow::Owned(
            api.setting(dir, "model", json!({"provider":provider,"model":name}))
                .await?,
        );
    } else {
        preflight(cfg, provider, name, level)?;
    }
    if variant(cfg) != Some(level) {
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
    use proteus_contracts::app_protocol::config::ConfigModel;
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
