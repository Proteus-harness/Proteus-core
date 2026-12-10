use super::*;

async fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    use tokio::io::AsyncWriteExt;
    let temporary = path.with_file_name(format!(
        ".config-builder-{}.tmp",
        crate::domain::new_call_id()
    ));
    let result = async {
        let mut file = tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)
            .await?;
        if let Ok(metadata) = tokio::fs::metadata(path).await {
            file.set_permissions(metadata.permissions()).await?;
        }
        file.write_all(bytes).await?;
        file.sync_all().await?;
        drop(file);
        tokio::fs::rename(&temporary, path).await?;
        Ok(())
    }
    .await;
    if result.is_err() {
        let _ = tokio::fs::remove_file(&temporary).await;
    }
    result
}

pub(in crate::app_server) fn config_builder_target_path(
    config_path: Option<&Path>,
) -> Option<PathBuf> {
    let path = config_path?;
    let selection = crate::core::config_selection(path).ok()?;
    let physical = crate::core::physical_config_path(path);
    let mut target = if physical.is_dir() {
        if !selection.is_empty() {
            return None;
        }
        physical.join(crate::core::CONFIG_BUILDER_OVERLAY)
    } else {
        std::fs::canonicalize(&physical).unwrap_or(physical)
    };
    for role in selection {
        target = crate::core::config_reference(&target, &role).ok()?;
    }
    Some(target)
}

#[derive(serde::Serialize)]
struct ModuleConfigToml<'a> {
    module_config: &'a BTreeMap<String, BTreeMap<String, Value>>,
}

pub(super) fn validate_module_config_toml(
    module_config: &BTreeMap<String, BTreeMap<String, Value>>,
) -> Result<()> {
    module_config_toml_document(module_config).map(|_| ())
}

fn module_config_toml_document(
    module_config: &BTreeMap<String, BTreeMap<String, Value>>,
) -> Result<toml_edit::DocumentMut> {
    let text = toml::to_string_pretty(&ModuleConfigToml { module_config })
        .context("module_config contains values that cannot be represented as TOML")?;
    text.parse::<toml_edit::DocumentMut>()
        .context("serialized module_config TOML could not be parsed")
}

/// Initial source must retain file references, not their resolved runtime text.
fn initial_profile_source(config: &AppConfig) -> AppConfig {
    let mut source = config.clone();
    for entry in &mut source.instructions {
        if entry.file.is_some() {
            entry.text = None;
        }
    }
    source
}

#[cfg(test)]
pub(super) async fn persist_config_builder(path: &Path, config: &AppConfig) -> Result<()> {
    persist_config_builder_with_components(path, config, &BTreeSet::new()).await
}

pub(super) async fn persist_config_builder_with_components(
    path: &Path,
    config: &AppConfig,
    component_ids: &BTreeSet<String>,
) -> Result<()> {
    let selection = crate::core::config_selection(path)?;
    let physical = crate::core::physical_config_path(path);
    if let Some(parent) = physical.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }

    if physical
        .extension()
        .is_some_and(|extension| extension == "json")
    {
        return persist_json_profile(path, config, component_ids).await;
    }

    let mut doc = if !tokio::fs::try_exists(&physical).await?
        && physical.file_name().and_then(|name| name.to_str())
            != Some(crate::core::CONFIG_BUILDER_OVERLAY)
    {
        anyhow::ensure!(selection.is_empty(), "inline-agent source is unavailable");
        super::inline_source::ensure_bootstrap_has_no_inline_references(config)?;
        toml::to_string_pretty(&initial_profile_source(config))
            .context("cannot serialize initial profile")?
            .parse::<toml_edit::DocumentMut>()?
    } else {
        read_toml_document_or_empty(&physical).await?
    };
    let mut outer = None;
    if !selection.is_empty() {
        let selected = super::inline_source::selected_toml_document(&mut doc, &selection)?;
        outer = Some(doc);
        doc = selected;
    }

    let baseline = source_baseline(path).await?;
    let model_changes = model_source_changed(config, baseline.as_ref());
    if model_changes.0
        && doc.get("model").is_none()
        && doc.get("active_provider").is_none()
        && let Some(outer) = &mut outer
    {
        super::inline_source::remove_selected_role_model(outer, &selection)?;
    }
    persist_toml_model_source(
        &mut doc,
        config,
        baseline.as_ref(),
        model_changes,
        !selection.is_empty(),
        AppConfig::inherited_model_choice_key(path)?,
    )?;
    super::models::toml_roles(&mut doc, config, baseline.as_ref())?;
    super::behaviors::toml(&mut doc, config, baseline.as_ref())?;
    if doc
        .get("permissions")
        .is_none_or(|item| !item.is_table_like())
    {
        doc["permissions"] = toml_edit::table();
    }
    doc["permissions"]["mode"] = toml_edit::value(permission_mode_str(config.permissions.mode));

    doc["modules"] = toml_edit::table();
    for (kind, id) in config.modules.iter() {
        doc["modules"][kind.as_str()] = toml_edit::value(id.to_owned());
    }

    doc["modules"]["hooks"] = toml_edit::value(
        config
            .modules
            .hooks
            .iter()
            .cloned()
            .collect::<toml_edit::Array>(),
    );

    if doc
        .get("agent_control")
        .is_none_or(|item| !item.is_table_like())
    {
        doc["agent_control"] = toml_edit::table();
    }
    doc["agent_control"]["surface"] = toml_edit::value(config.agent_control.surface.as_str());

    let preserve_model_settings =
        !selection.is_empty() && model_settings_unchanged(config, baseline.as_ref());
    let mut module_config_doc = module_config_toml_document(&config.module_config)?;
    if preserve_model_settings {
        if let Some(table) = module_config_doc
            .get_mut("module_config")
            .and_then(toml_edit::Item::as_table_like_mut)
        {
            match doc
                .get_mut("module_config")
                .and_then(|item| item.get_mut("model"))
            {
                Some(local) => {
                    table.insert("model", std::mem::take(local));
                }
                None => {
                    table.remove("model");
                }
            }
        }
    }
    doc["module_config"] = module_config_doc
        .as_table_mut()
        .remove("module_config")
        .unwrap_or_else(toml_edit::table);

    if doc.get("tools").is_none_or(|item| !item.is_table_like()) {
        doc["tools"] = toml_edit::table();
    }
    doc["tools"]["enabled"] = toml_edit::value(
        config
            .tools
            .enabled
            .iter()
            .cloned()
            .collect::<toml_edit::Array>(),
    );

    #[derive(serde::Serialize)]
    struct AddonsToml<'a> {
        addons: &'a crate::domain::AddonConfig,
        tools: McpToolsToml<'a>,
    }
    #[derive(serde::Serialize)]
    struct McpToolsToml<'a> {
        mcp_servers: &'a [crate::domain::ConfiguredMcpServerConfig],
    }
    let mut managed = toml::to_string_pretty(&AddonsToml {
        addons: &config.addons,
        tools: McpToolsToml {
            mcp_servers: &config.tools.mcp_servers,
        },
    })
    .context("addon settings cannot be represented as TOML")?
    .parse::<toml_edit::DocumentMut>()?;
    doc["addons"] = std::mem::take(&mut managed["addons"]);
    doc["tools"]["mcp_servers"] = std::mem::take(&mut managed["tools"]["mcp_servers"]);
    if !component_ids.is_empty() {
        // Persist only installed aliases, keeping unrelated inherited descriptors
        // driven by their fragments. Full touched descriptors retain launch controls.
        #[derive(serde::Serialize)]
        struct ComponentsToml<'a> {
            components: BTreeMap<&'a String, &'a crate::process_adapters::ProcessComponentConfig>,
        }
        let mut components = toml::to_string_pretty(&ComponentsToml {
            components: component_ids
                .iter()
                .filter_map(|id| config.components.get(id).map(|component| (id, component)))
                .collect(),
        })
        .context("components cannot be represented as TOML")?
        .parse::<toml_edit::DocumentMut>()?;
        if doc.get("components").is_none() {
            doc["components"] = toml_edit::table();
        }
        for id in component_ids {
            match components
                .get_mut("components")
                .and_then(|components| components.get_mut(id))
            {
                Some(component) => doc["components"][id] = std::mem::take(component),
                None => {
                    doc["components"]
                        .as_table_like_mut()
                        .context("config components must be a table")?
                        .remove(id);
                }
            }
        }
    }
    if let Some(mut source) = outer {
        super::inline_source::replace_selected_toml_document(&mut source, &selection, doc)?;
        atomic_write(&physical, source.to_string().as_bytes()).await?;
    } else {
        atomic_write(&physical, doc.to_string().as_bytes()).await?;
    }
    Ok(())
}

pub(super) async fn read_toml_document_or_empty(path: &Path) -> Result<toml_edit::DocumentMut> {
    let existing = match tokio::fs::read_to_string(path).await {
        Ok(existing) => existing,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => {
            return Err(error).with_context(|| format!("failed to read config {}", path.display()));
        }
    };
    existing
        .parse::<toml_edit::DocumentMut>()
        .map_err(|err| anyhow!("failed to parse config TOML at {}: {err}", path.display()))
}

/// Preserve unmanaged JSON keys just as the TOML overlay writer does.
async fn persist_json_profile(
    path: &Path,
    config: &AppConfig,
    component_ids: &BTreeSet<String>,
) -> Result<()> {
    let selection = crate::core::config_selection(path)?;
    let physical = crate::core::physical_config_path(path);
    let mut next = serde_json::to_value(config)?;
    let mut document: Value = match tokio::fs::read(&physical).await {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .with_context(|| format!("failed to parse config JSON at {}", path.display()))?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            anyhow::ensure!(selection.is_empty(), "inline-agent source is unavailable");
            super::inline_source::ensure_bootstrap_has_no_inline_references(config)?;
            serde_json::to_value(initial_profile_source(config))?
        }
        Err(error) => return Err(error.into()),
    };
    let baseline = source_baseline(path).await?;
    let model_changes = model_source_changed(config, baseline.as_ref());
    if model_changes.0 && !selection.is_empty() {
        let child = crate::core::selected_config_value_mut(&mut document, &selection)?;
        if child.get("model").is_none() && child.get("active_provider").is_none() {
            let (name, parents) = selection.split_last().unwrap();
            if let Some(roles) = crate::core::selected_config_value_mut(&mut document, parents)?
                .get_mut("agent_control")
                .and_then(|control| control.get_mut("roles"))
                .and_then(Value::as_array_mut)
            {
                if let Some(role) = roles
                    .iter_mut()
                    .find(|role| role.get("name").and_then(Value::as_str) == Some(name.as_str()))
                {
                    role.as_object_mut()
                        .context("agent role must be an object")?
                        .remove("model");
                }
            }
        }
    }
    let root = crate::core::selected_config_value_mut(&mut document, &selection)?
        .as_object_mut()
        .context("config JSON root must be an object")?;
    persist_json_model_source(
        root,
        config,
        baseline.as_ref(),
        model_changes,
        !selection.is_empty(),
        AppConfig::inherited_model_choice_key(path)?,
    )?;
    super::models::json_roles(root, config, baseline.as_ref())?;
    super::behaviors::json(root, config, baseline.as_ref())?;
    let preserve_model_settings =
        !selection.is_empty() && model_settings_unchanged(config, baseline.as_ref());
    let local_model_settings = preserve_model_settings
        .then(|| {
            root.get_mut("module_config")
                .and_then(|item| item.get_mut("model"))
                .map(Value::take)
        })
        .flatten();
    for key in ["modules", "module_config", "addons"] {
        let value = next.get_mut(key).map(Value::take).unwrap_or(Value::Null);
        root.insert(key.into(), value);
    }
    if preserve_model_settings {
        if let Some(settings) = root.get_mut("module_config").and_then(Value::as_object_mut) {
            match local_model_settings {
                Some(local) => {
                    settings.insert("model".into(), local);
                }
                None => {
                    settings.remove("model");
                }
            }
        }
    }
    for (section, keys) in [
        ("permissions", &["mode"][..]),
        ("agent_control", &["surface"][..]),
        ("tools", &["enabled", "mcp_servers"][..]),
    ] {
        let section_value = root.entry(section).or_insert_with(|| serde_json::json!({}));
        let section_value = section_value
            .as_object_mut()
            .with_context(|| format!("config JSON {section} must be an object"))?;
        for key in keys {
            let value = next
                .get_mut(section)
                .and_then(|section| section.get_mut(*key))
                .map(Value::take)
                .unwrap_or(Value::Null);
            section_value.insert((*key).into(), value);
        }
    }
    if !component_ids.is_empty() {
        let components = root
            .entry("components")
            .or_insert_with(|| serde_json::json!({}));
        let components = components
            .as_object_mut()
            .context("config JSON components must be an object")?;
        for id in component_ids {
            match next
                .get_mut("components")
                .and_then(|value| value.get_mut(id))
            {
                Some(component) => {
                    components.insert(id.clone(), component.take());
                }
                None => {
                    components.remove(id);
                }
            }
        }
    }
    atomic_write(&physical, &serde_json::to_vec_pretty(&document)?).await
}

async fn source_baseline(path: &Path) -> Result<Option<AppConfig>> {
    let physical = crate::core::physical_config_path(path);
    if physical.file_name().and_then(|name| name.to_str())
        == Some(crate::core::CONFIG_BUILDER_OVERLAY)
    {
        return AppConfig::load(physical.parent()).await.map(Some);
    }
    if !tokio::fs::try_exists(&physical).await? {
        return Ok(None);
    }
    AppConfig::load(Some(path)).await.map(Some)
}

// Effective settings include parent-owned entries. An unrelated inline save
// retains exactly the child's authored table, including its absence.
fn model_settings_unchanged(config: &AppConfig, baseline: Option<&AppConfig>) -> bool {
    baseline.is_some_and(|baseline| {
        config.module_config.get("model") == baseline.module_config.get("model")
    })
}

fn model_source_changed(config: &AppConfig, baseline: Option<&AppConfig>) -> (bool, bool) {
    let Some(baseline) = baseline else {
        return (true, false);
    };
    (
        super::models::source_choice(config) != super::models::source_choice(baseline),
        config.providers != baseline.providers,
    )
}

fn persist_toml_model_source(
    document: &mut toml_edit::DocumentMut,
    config: &AppConfig,
    baseline: Option<&AppConfig>,
    (choice_changed, presets_changed): (bool, bool),
    inline: bool,
    inherited_choice: Option<&str>,
) -> Result<()> {
    let choice = super::models::source_choice(config);
    if let Some(key) = inherited_choice {
        validate_inherited_model_edit(config, choice_changed, presets_changed)?;
        if choice_changed {
            document[key] = toml_edit::value(choice.as_ref().unwrap().clone());
        }
        return Ok(());
    }
    let named = document.get("models").is_some() || document.get("model").is_some();
    let had_providers = document.get("providers").is_some();
    // Unrelated edits must not turn the loader's inherited bootstrap choice
    // into a permanently pinned child model.
    let source_has_choice =
        document.get("model").is_some() || document.get("active_provider").is_some();
    if named || (!source_has_choice && !had_providers && (choice_changed || presets_changed)) {
        document.remove("active_provider");
        document.remove("providers");
        if presets_changed || had_providers {
            super::models::toml_presets(document, "models", config, baseline)?;
        }
        if source_has_choice || choice_changed || !inline {
            if let Some(name) = &choice {
                document["model"] = toml_edit::value(name.clone());
            } else {
                document.remove("model");
            }
        }
    } else {
        if presets_changed {
            super::models::toml_presets(document, "providers", config, baseline)?;
        }
        if source_has_choice || choice_changed || !inline {
            if let Some(name) = &choice {
                document["active_provider"] = toml_edit::value(name.clone());
            } else {
                document.remove("active_provider");
            }
        }
    }
    Ok(())
}

fn persist_json_model_source(
    source: &mut serde_json::Map<String, Value>,
    config: &AppConfig,
    baseline: Option<&AppConfig>,
    (choice_changed, presets_changed): (bool, bool),
    inline: bool,
    inherited_choice: Option<&str>,
) -> Result<()> {
    let choice = super::models::source_choice(config);
    if let Some(key) = inherited_choice {
        validate_inherited_model_edit(config, choice_changed, presets_changed)?;
        if choice_changed {
            source.insert(key.into(), Value::String(choice.as_ref().unwrap().clone()));
        }
        return Ok(());
    }
    let source_has_choice = source.contains_key("model") || source.contains_key("active_provider");
    let named = source.contains_key("models") || source.contains_key("model");
    let had_providers = source.contains_key("providers");
    if named || (!source_has_choice && !had_providers && (choice_changed || presets_changed)) {
        source.remove("active_provider");
        source.remove("providers");
        if presets_changed || had_providers {
            super::models::json_presets(source, "models", config, baseline)?;
        }
        if source_has_choice || choice_changed || !inline {
            if let Some(name) = &choice {
                source.insert("model".into(), Value::String(name.clone()));
            } else {
                source.remove("model");
            }
        }
    } else {
        if presets_changed {
            super::models::json_presets(source, "providers", config, baseline)?;
        }
        if source_has_choice || choice_changed || !inline {
            if let Some(name) = &choice {
                source.insert("active_provider".into(), Value::String(name.clone()));
            } else {
                source.remove("active_provider");
            }
        }
    }
    Ok(())
}

// An additive wrapper cannot delete an inherited selection or safely replace a
// catalogue's representation. Reject these edits before any atomic_write rather
// than publish source which normalizes differently (or cannot be reloaded).
fn validate_inherited_model_edit(
    config: &AppConfig,
    choice_changed: bool,
    presets_changed: bool,
) -> Result<()> {
    anyhow::ensure!(
        !presets_changed,
        "edit the included model catalogue at its owning source"
    );
    anyhow::ensure!(
        !choice_changed || super::models::source_choice(config).is_some(),
        "cannot remove an inherited model selection from an additive include wrapper"
    );
    Ok(())
}
