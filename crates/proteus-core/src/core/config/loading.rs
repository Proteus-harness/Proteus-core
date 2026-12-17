use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use proteus_contracts::contracts::domain_observer::ObservationDeclaration;
use proteus_module_protocol::UnaryProcessContract;
use serde_json::{Map, Value};

use super::reference::physical_source;
use super::{
    AppConfig, ConfigInputs, config_reference, config_selection, physical_config_path,
    selected_config_value_mut, with_config_selection,
};

mod connection_removal;

impl AppConfig {
    /// Per physical profile file, independent of the application and wire versions.
    pub(crate) const PROFILE_SCHEMA_VERSION: i64 = 1;

    /// Called only for an explicit field. An unmarked file uses the original schema.
    pub(crate) fn check_profile_version(path: &Path, version: Option<i64>) -> Result<()> {
        let Some(version) = version else {
            bail!(
                "invalid schema_version in {}: expected an integer",
                path.display()
            );
        };
        anyhow::ensure!(
            version == Self::PROFILE_SCHEMA_VERSION,
            "unsupported schema_version {version} in {}: expected {}",
            path.display(),
            Self::PROFILE_SCHEMA_VERSION,
        );
        Ok(())
    }

    pub async fn load(path: Option<&Path>) -> Result<Self> {
        Self::load_observed(path, &mut ConfigInputs::default()).await
    }

    /// Load typed implementation settings using additional host-provided
    /// contracts. Pass the same list to ModuleCatalog::from_config_with_unary_families.
    pub async fn load_with_unary_families(
        path: Option<&Path>,
        families: &[&'static UnaryProcessContract],
    ) -> Result<Self> {
        Self::load_with_domains(path, families, &[]).await
    }

    /// The embedding application declares contracts and typed observations.
    /// The profile can select them, but cannot define or change their shape.
    pub async fn load_with_domains(
        path: Option<&Path>,
        families: &[&'static UnaryProcessContract],
        points: &[ObservationDeclaration],
    ) -> Result<Self> {
        Self::load_observed_with_domains(path, &mut ConfigInputs::default(), families, points).await
    }

    pub(crate) async fn load_observed(
        path: Option<&Path>,
        inputs: &mut ConfigInputs,
    ) -> Result<Self> {
        Self::load_observed_with_domains(path, inputs, &[], &[]).await
    }

    async fn load_observed_with_domains(
        path: Option<&Path>,
        inputs: &mut ConfigInputs,
        families: &[&'static UnaryProcessContract],
        points: &[ObservationDeclaration],
    ) -> Result<Self> {
        if let Some(path) = path {
            let path = expand_user_path(path);
            let path = physical_source(&path);
            inputs.observe(path);
            if let Some(name) = config_name_ref(path)
                && let Some(dir) = default_config_dir()
            {
                inputs.observe(&named_config_path(name, &dir));
            }
        }
        let config_path = Self::resolve_config_path(path).await?;
        if let Some(path) = &config_path {
            inputs.observe(physical_source(path));
        }
        let load_path = match (path, config_path.as_deref()) {
            (None, Some(path))
                if config_selection(path)?.is_empty()
                    && !tokio::fs::try_exists(physical_source(path)).await? =>
            {
                None
            }
            (_, path) => path,
        };
        let config = if let Some(path) = load_path {
            Self::load_path_settings(path, inputs, None, None, families, points).await?
        } else {
            Self::default()
        };
        config.with_resolved_instructions(load_path, inputs).await
    }

    /// For a plain include wrapper, retain the inherited choice spelling before
    /// model normalization erases it. Inline sources and managed overlays have
    /// distinct ownership rules and are deliberately excluded.
    pub(crate) fn inherited_model_choice_key(path: &Path) -> Result<Option<&'static str>> {
        if !config_selection(path)?.is_empty() {
            return Ok(None);
        }
        let physical = physical_config_path(path);
        if !physical.is_file()
            || physical.file_name().and_then(|name| name.to_str())
                == Some(super::CONFIG_BUILDER_OVERLAY)
        {
            return Ok(None);
        }
        let mut local = load_config_value(&physical)?;
        let includes = take_config_includes(&mut local)?;
        if includes.is_empty()
            || ["models", "providers"]
                .iter()
                .any(|key| local.get(*key).is_some())
        {
            return Ok(None);
        }
        let mut inputs = ConfigInputs::default();
        let value = merge_config_includes(&physical, includes, |path| {
            load_config_path_value(path, &mut BTreeSet::new(), &mut inputs, None)
        })?;
        // Explicit JSON null has the same unselected semantics as omission.
        Ok(
            if value.get("model").is_some_and(|value| !value.is_null()) {
                Some("model")
            } else if value
                .get("active_provider")
                .is_some_and(|value| !value.is_null())
            {
                Some("active_provider")
            } else {
                None
            },
        )
    }

    pub async fn resolve_config_path(path: Option<&Path>) -> Result<Option<PathBuf>> {
        match path {
            Some(path) => Ok(Some(resolve_explicit_config_path(path).await?)),
            None => {
                if let Some(path) = default_config_path() {
                    config_selection(&path)?;
                    Ok(Some(path))
                } else {
                    Ok(None)
                }
            }
        }
    }

    pub fn named_config_destination_path(path: &Path) -> Option<PathBuf> {
        if !config_selection(path).ok()?.is_empty() {
            return None;
        }
        config_name_ref(path).map(|name| {
            let dir = default_config_dir();
            named_config_path(name, dir.as_deref().unwrap_or_else(|| Path::new("")))
        })
    }

    /// Validate a model proposal through the same source normalizer as loading,
    /// without writing a temporary file or publishing runtime state.
    pub(crate) async fn load_with_settings_edits(
        path: &Path,
        edits: Option<&super::ModelSourceEdits>,
        modes: Option<&BTreeMap<String, crate::domain::BehaviorModeDefinition>>,
    ) -> Result<Self> {
        let resolved = Self::resolve_config_path(Some(path))
            .await?
            .context("config path is unavailable")?;
        let mut inputs = ConfigInputs::default();
        Self::load_path_settings(&resolved, &mut inputs, edits, modes, &[], &[])
            .await?
            .with_resolved_instructions(Some(&resolved), &mut inputs)
            .await
    }

    async fn load_path_settings(
        path: &Path,
        inputs: &mut ConfigInputs,
        edits: Option<&super::ModelSourceEdits>,
        modes: Option<&BTreeMap<String, crate::domain::BehaviorModeDefinition>>,
        families: &[&'static UnaryProcessContract],
        points: &[ObservationDeclaration],
    ) -> Result<Self> {
        let selection = config_selection(path)?;
        let physical = physical_config_path(path);
        let metadata = tokio::fs::metadata(&physical)
            .await
            .with_context(|| format!("failed to inspect config path {}", physical.display()))?;
        let source_kind = if metadata.is_dir() { "dir" } else { "file" };
        if metadata.is_dir() && !selection.is_empty() {
            bail!("inline agent selection requires a single config file");
        }
        let project_local = |source: &mut Value| {
            selected_config_value_mut(source, &selection)
                .ok()
                .map(|source| super::model_settings::LocalSettings::capture(source))
        };
        // Take ownership evidence before merging includes so runtime and
        // editability both refer to this same parsed source.
        let mut captured_local = None;
        let mut capture_local = |canonical: &Path, source: &mut Value| {
            if metadata.is_file() && is_json_config(canonical) == is_json_config(&physical) {
                captured_local = Some(project_local(source));
            }
        };
        let mut value = load_config_path_value(
            &physical,
            &mut BTreeSet::new(),
            inputs,
            Some(&mut capture_local),
        )?;
        let local = match captured_local {
            Some(local) => local,
            // A symlink's named format can differ from the target format.
            // Preserve the local parse and its errors for that case.
            None if metadata.is_file() => {
                let mut local = load_config_value(&physical)?;
                project_local(&mut local)
            }
            None => None,
        };
        if let Some(edits) = edits {
            if edits.selected.is_some() {
                anyhow::ensure!(
                    super::model_settings::source_choice(&mut value, &selection)?.1,
                    "model selection is a full source definition; edit it at its owning source"
                );
            }
            let mut probe = value.clone();
            super::models::normalize_model_sources(&mut probe)?;
            // Normalization has already validated every profile. Ownership needs
            // just the aliases of this scope, including any inherited presets.
            let selected = selected_config_value_mut(&mut probe, &selection)?;
            let available = match selected.get("providers") {
                Some(Value::Object(entries)) => entries,
                None => &Map::new(),
                Some(_) => bail!("normalized providers must be an object"),
            };
            let source = Self::model_edit_target(&mut value, &selection, edits.selected.is_some())?;
            let ownership = super::ModelSourceMetadata::capture_roles(source, local.as_ref())
                .with_catalogue(local.as_ref(), available.keys(), None);
            drop(probe);
            ownership.apply(source, local.as_ref(), edits)?;
        }
        let edited_behavior = if let Some(modes) = modes {
            let source = selected_config_value_mut(&mut value, &selection)?;
            let existing = super::behavior_modes::source_modes(source)?;
            let ownership = super::BehaviorSourceMetadata::capture(
                local.as_ref(),
                &existing,
                metadata.is_file(),
            );
            anyhow::ensure!(
                ownership.writable,
                "behavior modes are inherited; edit their owning source"
            );
            // The replacement keeps this already checked ownership. The
            // local witness is not a second editable copy of the catalogue.
            source["modes"] = serde_json::to_value(modes)?;
            Some(ownership)
        } else {
            None
        };
        let (source_choice, choice_writable) =
            super::model_settings::source_choice(&mut value, &selection)?;
        let source_models = super::ModelSourceMetadata::capture_roles(
            selected_config_value_mut(&mut value, &selection)?,
            local.as_ref(),
        );
        // Resolve model names and shared model-only bindings before selecting a
        // child, so a source-local name has the same meaning in every role.
        super::models::normalize_model_sources(&mut value)?;
        if !selection.is_empty() {
            value = selected_config_value_mut(&mut value, &selection)?.take();
        }
        let source = std::path::absolute(&physical)
            .context("failed to make inline agent source path absolute")?;
        let source = with_config_selection(source, &selection)?;
        normalize_inline_configs(
            &mut value,
            &source,
            metadata.is_file(),
            inputs,
            families,
            points,
        )
        .await?;
        let mut config: Self = serde_json::from_value(value).with_context(|| {
            format!(
                "failed to build config from {source_kind} {}",
                path.display()
            )
        })?;
        config.model_source = source_models.with_catalogue(
            local.as_ref(),
            config.providers.keys(),
            edits.and_then(|edits| edits.presets.as_ref()),
        );
        config.behavior_source = edited_behavior.unwrap_or_else(|| {
            super::BehaviorSourceMetadata::capture(
                local.as_ref(),
                &config.modes,
                metadata.is_file(),
            )
        });
        config.model_source.choice = Some(source_choice);
        config.model_source.resolved_choice = config.active_provider.clone();
        config.model_source.choice_writable = choice_writable;
        config.validate_domains(families, points)?;
        Ok(config)
    }

    pub fn default_user_config_path() -> Option<PathBuf> {
        default_config_path()
    }

    /// Резолвит `[[instructions]]` entries с `file` в текст. Относительные
    /// пути считаются от каталога config-файла, чтобы один относительный
    /// путь работал и в repo, и в установленном `~/.config/.../configs/`.
    async fn with_resolved_instructions(
        mut self,
        config_path: Option<&Path>,
        inputs: &mut ConfigInputs,
    ) -> Result<Self> {
        if self.instructions.is_empty() {
            return Ok(self);
        }
        let base_dir = config_path.map(|path| {
            let path = physical_source(path);
            if path.is_dir() {
                path
            } else {
                path.parent().unwrap_or_else(|| Path::new("."))
            }
        });
        for entry in &mut self.instructions {
            match (&entry.text, &entry.file) {
                (Some(_), Some(file)) => bail!(
                    "instructions entry must set either text or file, not both: {}",
                    file.display()
                ),
                (None, None) => bail!("instructions entry must set text or file"),
                (Some(_), None) => {}
                (None, Some(file)) => {
                    let path = expand_user_path_from(base_dir, file.as_path());
                    inputs.observe(&path);
                    let text = tokio::fs::read_to_string(&path).await.with_context(|| {
                        format!("failed to read instructions file {}", path.display())
                    })?;
                    entry.text = Some(text);
                }
            }
        }
        Ok(self)
    }
}

/// Inline children own independent complete configs. Their process reference
/// points back to the same source rather than serializing transient files or
/// inheriting the parent's model, tools, or permissions.
async fn normalize_inline_configs(
    value: &mut Value,
    source: &Path,
    file_source: bool,
    inputs: &mut ConfigInputs,
    families: &[&'static UnaryProcessContract],
    points: &[ObservationDeclaration],
) -> Result<()> {
    let Some(roles) = value
        .get_mut("agent_control")
        .and_then(|control| control.get_mut("roles"))
        .and_then(Value::as_array_mut)
    else {
        return Ok(());
    };
    let mut names = BTreeSet::new();
    for role in roles {
        let name = role
            .get("name")
            .and_then(Value::as_str)
            .context("agent role must have a string name")?
            .to_owned();
        if name.trim().is_empty() || !names.insert(name.clone()) {
            bail!("agent role names must be nonempty and unique: {name:?}");
        }
        let Some(child) = role.get_mut("config").filter(|config| config.is_object()) else {
            continue;
        };
        if !file_source {
            bail!("inline agent configs require a single config file");
        }
        let reference = config_reference(source, &name)?;
        Box::pin(normalize_inline_configs(
            child, &reference, true, inputs, families, points,
        ))
        .await?;
        let config: AppConfig = serde_json::from_value(child.take())
            .with_context(|| format!("invalid inline config for agent role {name:?}"))?;
        config
            .validate_domains(families, points)
            .with_context(|| format!("invalid inline config for agent role {name:?}"))?;
        config
            .with_resolved_instructions(Some(&reference), inputs)
            .await
            .with_context(|| format!("invalid instructions for inline agent role {name:?}"))?;
        *child = Value::String(reference.to_string_lossy().into_owned());
    }
    Ok(())
}

type LocalCapture<'a> = &'a mut dyn FnMut(&Path, &mut Value);

fn load_config_path_value(
    path: &Path,
    stack: &mut BTreeSet<PathBuf>,
    inputs: &mut ConfigInputs,
    local_capture: Option<LocalCapture<'_>>,
) -> Result<Value> {
    inputs.observe(path);
    let canonical = std::fs::canonicalize(path)
        .with_context(|| format!("failed to inspect config path {}", path.display()))?;
    if !stack.insert(canonical.clone()) {
        bail!("config include cycle at {}", path.display());
    }

    let metadata = std::fs::metadata(&canonical)
        .with_context(|| format!("failed to inspect config path {}", canonical.display()))?;
    inputs.observe(&canonical);
    let value = if metadata.is_dir() {
        load_config_dir_value(&canonical, stack, inputs)?
    } else {
        let mut local = load_config_value(&canonical)?;
        if let Some(capture) = local_capture {
            capture(&canonical, &mut local);
        }
        merge_config_file_value(&canonical, local, stack, inputs)?
    };

    stack.remove(&canonical);
    Ok(value)
}

fn load_config_dir_value(
    path: &Path,
    stack: &mut BTreeSet<PathBuf>,
    inputs: &mut ConfigInputs,
) -> Result<Value> {
    let entries = std::fs::read_dir(path)
        .with_context(|| format!("failed to read config dir {}", path.display()))?;
    let mut files = Vec::new();
    let mut overlay = None;
    for entry in entries {
        let entry = entry?;
        if !entry.file_type()?.is_file() {
            continue;
        }
        let file = entry.path();
        if super::files::has_config_extension(&file) {
            if file.ends_with(super::CONFIG_BUILDER_OVERLAY) {
                overlay = Some(file);
            } else {
                files.push(file);
            }
        }
    }
    files.sort();

    let mut merged = Value::Object(Map::new());
    for file in files {
        let value = load_config_path_value(&file, stack, inputs, None)?;
        merge_config_value(&mut merged, value);
    }
    if let Some(overlay) = overlay {
        let value = load_config_path_value(&overlay, stack, inputs, None)?;
        // Builder selections replace these complete managed objects, including
        // removal of optional slots and active_provider. Other fields still merge.
        let object = merged.as_object_mut().expect("config merge is an object");
        for key in ["modules", "module_config", "active_provider", "model"] {
            object.remove(key);
        }
        merge_config_value(&mut merged, value);
    }

    Ok(merged)
}

fn merge_config_file_value(
    path: &Path,
    mut value: Value,
    stack: &mut BTreeSet<PathBuf>,
    inputs: &mut ConfigInputs,
) -> Result<Value> {
    let includes = take_config_includes(&mut value)?;
    if includes.is_empty() {
        return Ok(value);
    }

    let mut merged = merge_config_includes(path, includes, |include| {
        load_config_path_value(include, stack, inputs, None)
            .with_context(|| format!("failed to include config {}", include.display()))
    })?;
    merge_config_value(&mut merged, value);
    Ok(merged)
}

// Both consumers resolve and merge the same include declarations. The caller
// supplies its own cycle stack, source observations and error context.
fn merge_config_includes(
    path: &Path,
    includes: Vec<PathBuf>,
    mut read: impl FnMut(&Path) -> Result<Value>,
) -> Result<Value> {
    let base_dir = path.parent().unwrap_or_else(|| Path::new("."));
    let mut merged = Value::Object(Map::new());
    for include in includes {
        let include = expand_user_path_from(Some(base_dir), include);
        merge_config_value(&mut merged, read(&include)?);
    }
    Ok(merged)
}

fn take_config_includes(value: &mut Value) -> Result<Vec<PathBuf>> {
    let Some(obj) = value.as_object_mut() else {
        return Ok(Vec::new());
    };
    let Some(include) = obj.remove("include") else {
        return Ok(Vec::new());
    };
    match include {
        Value::String(path) => Ok(vec![PathBuf::from(path)]),
        Value::Array(paths) => paths
            .into_iter()
            .map(|path| match path {
                Value::String(path) => Ok(PathBuf::from(path)),
                other => bail!("config include entries must be strings, got {other}"),
            })
            .collect(),
        other => bail!("config include must be a string or array of strings, got {other}"),
    }
}

fn default_config_path() -> Option<PathBuf> {
    default_config_path_from_env(|key| env::var_os(key))
}

pub(super) fn default_config_path_from_env(
    mut get: impl FnMut(&str) -> Option<std::ffi::OsString>,
) -> Option<PathBuf> {
    if let Some(path) = get("PROTEUS_CONFIG_PATH") {
        return Some(PathBuf::from(path));
    }

    if let Some(config_home) = get("PROTEUS_CONFIG_HOME") {
        return Some(PathBuf::from(config_home).join("configs/config.toml"));
    }

    if let Some(home) = get("HOME") {
        return Some(PathBuf::from(home).join(".config/Proteus-harness/configs/config.toml"));
    }

    get("XDG_CONFIG_HOME").map(|xdg_config_home| {
        PathBuf::from(xdg_config_home).join("Proteus-harness/configs/config.toml")
    })
}

pub(super) fn default_config_dir() -> Option<PathBuf> {
    default_config_path()
        .map(|path| physical_config_path(&path))
        .and_then(|path| path.parent().map(Path::to_path_buf))
}

async fn resolve_explicit_config_path(path: &Path) -> Result<PathBuf> {
    let path = expand_user_path(path);
    let selection = config_selection(&path)?;
    let Some(name) = config_name_ref(physical_source(&path)) else {
        // Already validated above; an explicit path needs no role re-encoding.
        return Ok(path);
    };
    let config_dir = default_config_dir();
    let resolved = resolve_config_name_path(name, config_dir.as_deref()).await?;
    with_config_selection(resolved, selection)
}

pub(super) async fn resolve_config_name_path(
    name: &str,
    config_dir: Option<&Path>,
) -> Result<PathBuf> {
    let Some(dir) = config_dir else {
        bail!("config name '{name}' was not found; no config candidates were available");
    };
    let path = named_config_path(name, dir);
    if tokio::fs::try_exists(&path).await? {
        return Ok(path);
    }
    bail!(
        "config name '{name}' was not found; looked for {}",
        path.display()
    )
}

fn named_config_path(name: &str, dir: &Path) -> PathBuf {
    dir.join(format!("{name}.config.toml"))
}

pub(super) fn config_name_ref(path: &Path) -> Option<&str> {
    if path.is_absolute() || path.components().count() != 1 || path.extension().is_some() {
        return None;
    }
    let name = path.as_os_str().to_str()?;
    if name.is_empty() || name == "." || name == ".." || name.contains('/') || name.contains('\\') {
        return None;
    }
    Some(name)
}

fn is_json_config(path: &Path) -> bool {
    path.extension().and_then(|extension| extension.to_str()) == Some("json")
}

fn load_config_value(path: &Path) -> Result<Value> {
    let content = std::fs::read_to_string(path)
        .with_context(|| format!("failed to read config {}", path.display()))?;

    let mut value: Value = if is_json_config(path) {
        serde_json::from_str(&content)
            .with_context(|| format!("failed to parse JSON config {}", path.display()))?
    } else {
        let value = toml::from_str::<toml::Value>(&content)
            .with_context(|| format!("failed to parse TOML config {}", path.display()))?;
        serde_json::to_value(value)
            .with_context(|| format!("failed to normalize TOML config {}", path.display()))?
    };
    // Check each source before merging. A parent must never mask an unsupported
    // include, and file metadata must not become part of a runtime AppConfig.
    if let Some(version) = value
        .as_object_mut()
        .and_then(|root| root.remove("schema_version"))
    {
        AppConfig::check_profile_version(path, version.as_i64())?;
    }
    Ok(value)
}

fn merge_config_value(base: &mut Value, overlay: Value) {
    match (base, overlay) {
        (Value::Object(base), Value::Object(overlay)) => {
            for (key, value) in overlay {
                merge_config_value(base.entry(key).or_insert(Value::Null), value);
            }
        }
        (base, overlay) => {
            *base = overlay;
        }
    }
}

pub fn expand_user_path(path: impl AsRef<Path>) -> PathBuf {
    expand_user_path_with_home(path.as_ref(), env::var_os("HOME").as_deref())
}

/// Expand a user path relative to its source base without reading the filesystem.
pub(in crate::core) fn expand_user_path_from(
    base: Option<&Path>,
    path: impl AsRef<Path> + Into<PathBuf>,
) -> PathBuf {
    let path = expand_user_path_with_home(path, env::var_os("HOME").as_deref());
    match base {
        Some(base) if path.is_relative() => base.join(path),
        _ => path,
    }
}

pub(super) fn expand_user_path_with_home(
    path: impl AsRef<Path> + Into<PathBuf>,
    home: Option<&std::ffi::OsStr>,
) -> PathBuf {
    let (Some(path_str), Some(home)) = (path.as_ref().to_str(), home) else {
        return path.into();
    };
    let tail = ["~", "$HOME", "${HOME}"]
        .into_iter()
        .find_map(|prefix| path_str.strip_prefix(prefix));
    if tail == Some("") {
        return PathBuf::from(home);
    }
    if let Some(child) = tail.and_then(|tail| tail.strip_prefix('/')) {
        return Path::new(home).join(child);
    }
    path.into()
}
