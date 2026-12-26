use super::*;

type Presets = BTreeMap<String, crate::core::ProviderProfileConfig>;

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
    let target = if physical.is_dir() {
        if !selection.is_empty() {
            return None;
        }
        physical.join(crate::core::CONFIG_BUILDER_OVERLAY)
    } else {
        std::fs::canonicalize(&physical).unwrap_or(physical)
    };
    crate::core::with_config_selection(target, selection).ok()
}

#[derive(serde::Serialize)]
struct ModuleConfigToml<'a> {
    module_config: &'a BTreeMap<String, BTreeMap<String, Value>>,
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
fn initial_profile_source(config: &AppConfig) -> std::borrow::Cow<'_, AppConfig> {
    let mut source = std::borrow::Cow::Borrowed(config);
    for (index, entry) in config.instructions.iter().enumerate() {
        if entry.file.is_some() && entry.text.is_some() {
            source.to_mut().instructions[index].text = None;
        }
    }
    source
}

#[cfg(test)]
pub(super) async fn persist_config_builder(path: &Path, config: &AppConfig) -> Result<()> {
    // Typed tests have no request. Infer whether they edited the slot directly.
    let keep = !crate::core::config_selection(path)?.is_empty()
        && source_baseline(path)
            .await?
            .is_some_and(|old| old.module_config.get("model") == config.module_config.get("model"));
    prepare_profile_write(
        path,
        config,
        &BTreeSet::new(),
        Some(&config.providers),
        keep.then_some(&[]),
    )?
    .await
}

/// Validate the format before building workers, but defer every filesystem
/// mutation to the publication callback. Keep the checked TOML paired with
/// its input; there is no second serialization or parse during commit.
pub(super) fn prepare_profile_write(
    path: &Path,
    config: &AppConfig,
    component_ids: &BTreeSet<String>,
    inline_presets: Option<&Presets>,
    model_delta: Option<&[String]>,
) -> Result<impl Future<Output = Result<()>>> {
    let toml = match crate::core::physical_config_path(path).extension() {
        Some(ext) if ext == "json" => None,
        _ => Some(module_config_toml_document(&config.module_config)?),
    };
    Ok(write_profile(
        path,
        config,
        component_ids,
        inline_presets,
        model_delta,
        toml,
    ))
}

async fn write_profile(
    path: &Path,
    config: &AppConfig,
    component_ids: &BTreeSet<String>,
    inline_presets: Option<&Presets>,
    model_delta: Option<&[String]>,
    toml: Option<toml_edit::DocumentMut>,
) -> Result<()> {
    let selection = crate::core::config_selection(path)?;
    let model_delta = model_delta.filter(|_| !selection.is_empty());
    // The effective child catalogue may have gained parent aliases after a
    // selection reset. Only persist the local replacement (including {}).
    let presets = if selection.is_empty() {
        Some(&config.providers)
    } else {
        inline_presets
    };
    let physical = crate::core::physical_config_path(path);
    if let Some(parent) = physical.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }

    let Some(module_config_doc) = toml else {
        return persist_json_profile(path, config, component_ids, presets, model_delta).await;
    };

    let missing = !tokio::fs::try_exists(&physical).await?;
    let overlay = physical.file_name().and_then(|name| name.to_str())
        == Some(crate::core::CONFIG_BUILDER_OVERLAY);
    let mut doc = if missing && !overlay {
        anyhow::ensure!(selection.is_empty(), "inline-agent source is unavailable");
        super::inline_source::ensure_bootstrap_has_no_inline_references(config)?;
        toml::to_string_pretty(&initial_profile_source(config))
            .context("cannot serialize initial profile")?
            .parse::<toml_edit::DocumentMut>()?
    } else {
        read_toml_document_or_empty(&physical).await?
    };
    if let Some(version) = doc.get("schema_version") {
        AppConfig::check_profile_version(&physical, version.as_integer())?;
    }
    let baseline = source_baseline(path).await?;
    let model_changes = model_source_changes(config, baseline.as_ref(), presets);
    let inherited_choice = AppConfig::inherited_model_choice_key(path)?;
    super::inline_source::edit_toml_document(
        &mut doc,
        &selection,
        model_changes.choice,
        |target| {
            project_toml_fields(
                target,
                config,
                baseline.as_ref(),
                model_changes,
                inherited_choice,
                model_delta,
                component_ids,
                module_config_doc,
                !selection.is_empty(),
                missing && overlay,
            )
        },
    )?;
    let mut rendered = doc.to_string();
    if !doc.contains_key("schema_version") {
        // A root key must precede any table. Preserve the user's file header.
        let offset = rendered
            .split_inclusive('\n')
            .take_while(|line| {
                line.ends_with('\n')
                    && (line.trim().is_empty() || line.trim_start().starts_with('#'))
            })
            .map(str::len)
            .sum();
        rendered.insert_str(
            offset,
            &format!("schema_version = {}\n", AppConfig::PROFILE_SCHEMA_VERSION),
        );
    }
    atomic_write(&physical, rendered.as_bytes()).await?;
    Ok(())
}

/// Write managed settings directly into the selected table; only the outer
/// document owns its header, compatibility marker, and disk transaction.
#[allow(clippy::too_many_arguments)]
fn project_toml_fields(
    doc: &mut toml_edit::Table,
    config: &AppConfig,
    baseline: Option<&AppConfig>,
    model_changes: ModelSourceChanges<'_>,
    inherited_choice: Option<&str>,
    model_delta: Option<&[String]>,
    component_ids: &BTreeSet<String>,
    mut module_config_doc: toml_edit::DocumentMut,
    inline: bool,
    new_overlay: bool,
) -> Result<()> {
    persist_toml_model_source(
        doc,
        config,
        baseline,
        model_changes,
        inline,
        inherited_choice,
    )?;
    super::models::toml_roles(doc, super::models::changed_roles(config, baseline))?;
    super::behaviors::toml(doc, &config.modes, baseline.map(|b| &b.modes))?;
    toml_fields::ensure_table_shape(doc, "permissions");
    doc["permissions"]["mode"] = toml_edit::value(permission_mode_str(config.permissions.mode));

    // Keep authored filters in their original table. Copying resolved
    // subscriptions into an include wrapper would shadow its parent.
    match doc.get_mut("modules") {
        Some(toml_edit::Item::Table(table)) => table.retain(|key, _| key == "hook_events"),
        Some(toml_edit::Item::Value(toml_edit::Value::InlineTable(table))) => {
            table.retain(|key, _| key == "hook_events");
        }
        _ => doc["modules"] = toml_edit::table(),
    }
    // Only a new directory overlay must take ownership of the merged map.
    if new_overlay {
        let filters = toml::to_string_pretty(&config.modules.hook_events)?
            .parse::<toml_edit::DocumentMut>()?
            .into_table();
        if !filters.is_empty() {
            doc["modules"]["hook_events"] = toml_edit::Item::Table(filters);
        }
    }
    for (kind, id) in config.modules.iter() {
        doc["modules"][kind.as_str()] = toml_edit::value(id.to_owned());
    }

    doc["modules"]["hooks"] = toml_fields::string_array(&config.modules.hooks);
    if baseline
        .as_ref()
        .is_some_and(|old| old.disabled_components != config.disabled_components)
    {
        let value = toml::to_string(
            &serde_json::json!({"disabled_components":config.disabled_components}),
        )?
        .parse::<toml_edit::DocumentMut>()?;
        doc["disabled_components"] = value["disabled_components"].clone();
    }
    if baseline
        .as_ref()
        .is_some_and(|old| old.disabled_model_connections != config.disabled_model_connections)
    {
        doc["disabled_model_connections"] = toml_fields::string_array(
            &config
                .disabled_model_connections
                .iter()
                .cloned()
                .collect::<Vec<_>>(),
        );
    }

    toml_fields::ensure_table_shape(doc, "agent_control");
    doc["agent_control"]["surface"] = toml_edit::value(config.agent_control.surface.as_str());

    if let Some(ids) = model_delta {
        let settings = module_config_doc["module_config"]
            .as_table_like_mut()
            .context("module_config must be a table")?;
        let mut local = doc
            .get_mut("module_config")
            .and_then(toml_edit::Item::as_table_like_mut)
            .and_then(|table| table.remove("model"));
        let mut merged = settings
            .get_mut("model")
            .and_then(toml_edit::Item::as_table_like_mut);
        for id in ids {
            if let Some(value) = merged.as_deref_mut().and_then(|slot| slot.remove(id)) {
                local
                    .get_or_insert_with(toml_edit::table)
                    .as_table_like_mut()
                    .context("model settings must be a table")?
                    .insert(id, value);
            } else if let Some(table) = local.as_mut().and_then(toml_edit::Item::as_table_like_mut)
            {
                table.remove(id);
            }
        }
        if let Some(slot) = local {
            settings.insert("model", slot);
        } else {
            settings.remove("model");
        }
    }
    doc["module_config"] = module_config_doc
        .as_table_mut()
        .remove("module_config")
        .unwrap_or_else(toml_edit::table);

    toml_fields::ensure_table_shape(doc, "tools");
    doc["tools"]["enabled"] = toml_fields::string_array(&config.tools.enabled);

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
    let servers = &mut managed["tools"]["mcp_servers"];
    // Nonempty lists serialize as an array of tables, not an inline value.
    if doc["tools"].is_inline_table() {
        servers.make_value();
    }
    doc["tools"]["mcp_servers"] = std::mem::take(servers);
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
        let mut updates = components
            .get_mut("components")
            .and_then(toml_edit::Item::as_table_like_mut);
        let inline = doc["components"].is_inline_table();
        let target = doc["components"]
            .as_table_like_mut()
            .context("config components must be a table")?;
        for id in component_ids {
            // Remove consumes only real entries; Item::get_mut creates missing keys.
            let Some(component) = updates.as_deref_mut().and_then(|table| table.remove(id)) else {
                target.remove(id);
                continue;
            };
            // Preserve existing key formatting in regular tables. Inline maps
            // need TableLike::insert to convert a table into an inline value.
            if !inline && let Some(old) = target.get_mut(id) {
                *old = component;
            } else {
                target.insert(id, component);
            }
        }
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
    presets: Option<&Presets>,
    model_delta: Option<&[String]>,
) -> Result<()> {
    use serde_json::to_value;

    let selection = crate::core::config_selection(path)?;
    let physical = crate::core::physical_config_path(path);
    let mut document: Value = match tokio::fs::read(&physical).await {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .with_context(|| format!("failed to parse config JSON at {}", path.display()))?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            anyhow::ensure!(selection.is_empty(), "inline-agent source is unavailable");
            super::inline_source::ensure_bootstrap_has_no_inline_references(config)?;
            to_value(initial_profile_source(config))?
        }
        Err(error) => return Err(error.into()),
    };
    if let Some(version) = document.get("schema_version") {
        AppConfig::check_profile_version(&physical, version.as_i64())?;
    } else {
        document
            .as_object_mut()
            .context("config JSON root must be an object")?
            .insert(
                "schema_version".into(),
                AppConfig::PROFILE_SCHEMA_VERSION.into(),
            );
    }
    let baseline = source_baseline(path).await?;
    let model_changes = model_source_changes(config, baseline.as_ref(), presets);
    let root = AppConfig::model_edit_target(&mut document, &selection, model_changes.choice)?
        .as_object_mut()
        .context("config JSON root must be an object")?;
    if baseline
        .as_ref()
        .is_some_and(|old| old.disabled_components != config.disabled_components)
    {
        root.insert(
            "disabled_components".into(),
            serde_json::to_value(&config.disabled_components)?,
        );
    }
    if baseline
        .as_ref()
        .is_some_and(|old| old.disabled_model_connections != config.disabled_model_connections)
    {
        root.insert(
            "disabled_model_connections".into(),
            serde_json::to_value(&config.disabled_model_connections)?,
        );
    }
    persist_json_model_source(
        root,
        config,
        baseline.as_ref(),
        model_changes,
        !selection.is_empty(),
        AppConfig::inherited_model_choice_key(path)?,
    )?;
    super::models::json_roles(
        root,
        super::models::changed_roles(config, baseline.as_ref()),
    )?;
    super::behaviors::json(root, &config.modes, baseline.as_ref().map(|b| &b.modes))?;
    // Only the bootstrap above owns the whole document. On an edit, project
    // managed fields directly; never rebuild resolved roles, the full model
    // catalogue, instruction bodies or unrelated components just to discard them.
    let mut module_config = to_value(&config.module_config)?;
    let mut modules = to_value(&config.modules)?;
    if let Some(ids) = model_delta {
        let settings = module_config
            .as_object_mut()
            .context("module_config must be an object")?;
        let mut local = root
            .get_mut("module_config")
            .and_then(Value::as_object_mut)
            .and_then(|table| table.remove("model"));
        let mut merged = settings.get_mut("model").and_then(Value::as_object_mut);
        for id in ids {
            if let Some(value) = merged.as_deref_mut().and_then(|slot| slot.remove(id)) {
                local.get_or_insert_with(|| serde_json::json!({}))[id] = value;
            } else if let Some(entries) = local.as_mut().and_then(Value::as_object_mut) {
                entries.remove(id);
            }
        }
        if let Some(slot) = local {
            settings.insert("model".into(), slot);
        } else {
            settings.remove("model");
        }
    }
    // Include wrappers own only their authored filter keys. Saving the
    // resolved map would pin parent entries after the next reload.
    if selection.is_empty()
        && root
            .get("include")
            .is_some_and(|v| v.as_array().is_none_or(|paths| !paths.is_empty()))
    {
        let modules = modules
            .as_object_mut()
            .context("modules must be an object")?;
        if let Some(local) = root
            .get_mut("modules")
            .and_then(|m| m.get_mut("hook_events"))
        {
            modules.insert("hook_events".into(), local.take());
        } else {
            modules.retain(|key, _| key != "hook_events");
        }
    }
    root.insert("modules".into(), modules);
    root.insert("module_config".into(), module_config);
    root.insert("addons".into(), to_value(&config.addons)?);
    for (section, key, value) in [
        ("permissions", "mode", to_value(config.permissions.mode)?),
        (
            "agent_control",
            "surface",
            to_value(config.agent_control.surface)?,
        ),
        ("tools", "enabled", to_value(&config.tools.enabled)?),
        ("tools", "mcp_servers", to_value(&config.tools.mcp_servers)?),
    ] {
        json_child(root, section)
            .with_context(|| format!("config JSON {section} must be an object"))?
            .insert(key.into(), value);
    }
    if !component_ids.is_empty() {
        let components =
            json_child(root, "components").context("config JSON components must be an object")?;
        for id in component_ids {
            match config.components.get(id) {
                Some(component) => {
                    components.insert(id.clone(), to_value(component)?);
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

/// A supplied model slot replaces it entirely, even with {}. Otherwise the
/// local source owns only its old entries plus explicitly seeded/removed IDs.
/// Component aliases are not export IDs. An empty delta keeps absence, too.
pub(super) fn model_settings_delta(
    request: &proteus_contracts::app_protocol::http::SetConfigBuilderRequest,
) -> Option<Vec<String>> {
    (!request.module_config.contains_key("model")).then(|| {
        request
            .component_packages
            .iter()
            .filter_map(|package| package.initial_config.get("model"))
            .flat_map(|settings| settings.keys())
            .chain(&request.remove_model_connections)
            .cloned()
            .collect()
    })
}

struct ModelSourceChanges<'a> {
    choice: bool,
    presets: Option<&'a Presets>,
}

fn model_source_changes<'a>(
    config: &AppConfig,
    baseline: Option<&AppConfig>,
    presets: Option<&'a Presets>,
) -> ModelSourceChanges<'a> {
    ModelSourceChanges {
        choice: baseline.is_none_or(|old| {
            super::models::source_choice(config) != super::models::source_choice(old)
        }),
        presets: presets.filter(|map| baseline.is_some_and(|old| *map != &old.providers)),
    }
}

// JSON and TOML encode the same source-selection rules. Keep the writers
// responsible for syntax, not for choosing between current and legacy keys.
struct ModelSourceKeys<'a> {
    remove_legacy: bool,
    presets: Option<&'static str>,
    choice: Option<&'a str>,
}

fn model_source_keys<'a>(
    inherited: Option<&'a str>,
    choice: Option<&str>,
    has: impl Fn(&str) -> bool,
    changes: &ModelSourceChanges<'_>,
    inline: bool,
) -> Result<ModelSourceKeys<'a>> {
    let choice_changed = changes.choice;
    let presets_changed = changes.presets.is_some();
    if let Some(key) = inherited {
        // An additive include wrapper can change its choice, but cannot
        // remove a parent's choice or replace its catalogue.
        anyhow::ensure!(
            !presets_changed,
            "edit the included model catalogue at its owning source"
        );
        anyhow::ensure!(
            !choice_changed || choice.is_some(),
            "cannot remove an inherited model selection from an additive include wrapper"
        );
        return Ok(ModelSourceKeys {
            remove_legacy: false,
            presets: None,
            choice: choice_changed.then_some(key),
        });
    }
    let has_model = has("model");
    let has_choice = has_model || has("active_provider");
    let has_providers = has("providers");
    let named = has_model
        || has("models")
        || (!has_choice && !has_providers && (choice_changed || presets_changed));
    // A child may use "model" with "providers". Renaming its catalogue
    // would change whether it inherits the parent's models.
    let named_presets = named && !(inline && has_providers);
    let presets_key = if named_presets { "models" } else { "providers" };
    let choice_key = if named { "model" } else { "active_provider" };
    Ok(ModelSourceKeys {
        remove_legacy: named_presets,
        presets: (presets_changed || (named_presets && has_providers)).then_some(presets_key),
        // An unrelated inline save must not pin its inherited model.
        choice: (has_choice || choice_changed || !inline).then_some(choice_key),
    })
}

fn persist_toml_model_source(
    document: &mut toml_edit::Table,
    config: &AppConfig,
    baseline: Option<&AppConfig>,
    changes: ModelSourceChanges<'_>,
    inline: bool,
    inherited_choice: Option<&str>,
) -> Result<()> {
    let choice = super::models::source_choice(config);
    let keys = model_source_keys(
        inherited_choice,
        choice,
        |key| document.get(key).is_some(),
        &changes,
        inline,
    )?;
    if keys.remove_legacy {
        document.remove("active_provider");
        document.remove("providers");
    }
    if let Some(key) = keys.presets {
        let presets = changes.presets.unwrap_or(&config.providers);
        super::models::toml_presets(document, key, presets, baseline)?;
        // An emptied implicit or dotted table would otherwise disappear.
        if inline
            && presets.is_empty()
            && let Some(table) = document[key].as_table_mut()
        {
            table.set_implicit(false);
            table.set_dotted(false);
        }
    }
    if let Some(key) = keys.choice {
        if let Some(name) = choice {
            document[key] = toml_edit::value(name);
        } else {
            document.remove(key);
        }
    }
    Ok(())
}

fn persist_json_model_source(
    source: &mut serde_json::Map<String, Value>,
    config: &AppConfig,
    baseline: Option<&AppConfig>,
    changes: ModelSourceChanges<'_>,
    inline: bool,
    inherited_choice: Option<&str>,
) -> Result<()> {
    let choice = super::models::source_choice(config);
    // A null child field is not a local choice. Preserve it on unrelated
    // saves, and let the catalogue select the spelling on a real edit.
    let null_choice = inline && source.get("model").is_some_and(Value::is_null);
    let keys = model_source_keys(
        inherited_choice,
        choice,
        |key| !(null_choice && key == "model") && source.contains_key(key),
        &changes,
        inline,
    )?;
    if keys.remove_legacy {
        source.remove("active_provider");
        source.remove("providers");
    }
    if let Some(key) = keys.presets {
        let presets = changes.presets.unwrap_or(&config.providers);
        super::models::json_presets(source, key, presets, baseline)?;
    }
    if let Some(key) = keys.choice {
        if null_choice {
            source.remove("model");
        }
        if let Some(name) = choice {
            source.insert(key.into(), Value::String(name.to_owned()));
        } else {
            source.remove(key);
        }
    }
    Ok(())
}
