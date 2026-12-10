use std::{
    fmt::Write as _,
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use proteus_core::core::AppConfig;

const CODING_PROFILE_CONFIG: &str =
    include_str!("../../../examples/configs/proteus.coding.example.toml");
const CODEX_PROFILE_CONFIG: &str = include_str!("../../../configs/fragments/codex-profile.toml");
const CODEX_RUNTIME_CONFIG: &str = include_str!("../../../configs/fragments/codex-runtime.toml");
const CODEX_BEHAVIOR_CONFIG: &str = include_str!("../../../configs/fragments/codex-behavior.toml");
const CODEX_COMPONENTS_CONFIG: &str =
    include_str!("../../../configs/fragments/codex-components.toml");
const CODEX_PEER_RUNTIME_CONFIG: &str =
    include_str!("../../../configs/fragments/codex-peer-runtime.toml");
const CODEX_EXPLORE_PEER_CONFIG: &str =
    include_str!("../../../configs/fragments/codex-explore-peer.toml");
const CODEX_CODER_PEER_CONFIG: &str =
    include_str!("../../../configs/fragments/codex-coder-peer.toml");
const PROVIDER_PROFILE_CONFIG: &str =
    include_str!("../../../configs/proteus.provider.example.toml");
const SAFE_PROFILE_CONFIG: &str = include_str!("../../../examples/configs/proteus.example.toml");
const DIRECT_PATCH_PROMPT: &str = include_str!("../../../configs/prompts/direct-patch.md");
const DIRECT_PATCH_PROMPT_FILE: &str = "prompts/direct-patch.md";
const CODEX_DEFAULT_PROMPT: &str = include_str!("../../../configs/prompts/codex-default.md");
const CODEX_EXPLORE_PROMPT: &str = include_str!("../../../configs/prompts/codex-explore.md");
const CODEX_CODER_PROMPT: &str = include_str!("../../../configs/prompts/codex-coder.md");
/// Относительный путь совпадает с `file` в codex-конфиге: резолвится от
/// каталога config-файла.
const CODEX_PROMPT_FILE: &str = "prompts/codex-default.md";
const CODEX_EXPLORE_PROMPT_FILE: &str = "prompts/codex-explore.md";
const CODEX_CODER_PROMPT_FILE: &str = "prompts/codex-coder.md";
const CODEX_RUNTIME_FILE: &str = "fragments/codex-runtime.toml";
const CODEX_BEHAVIOR_FILE: &str = "fragments/codex-behavior.toml";
const CODEX_COMPONENTS_FILE: &str = "fragments/codex-components.toml";
const CODEX_PEER_RUNTIME_FILE: &str = "fragments/codex-peer-runtime.toml";
const CODEX_EXPLORE_PEER_FILE: &str = "fragments/codex-explore-peer.toml";
const CODEX_CODER_PEER_FILE: &str = "fragments/codex-coder-peer.toml";
const CODEX_EXPLORE_CONFIG_FILE: &str = "codex-explore.config.toml";
const CODEX_CODER_CONFIG_FILE: &str = "codex-coder.config.toml";
pub(crate) const INIT_CONFIG_FILE: &str = "config.toml";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InitProfile {
    Coding,
    Codex,
    Full,
    Safe,
}

impl InitProfile {
    fn preset_name(self) -> &'static str {
        match self {
            Self::Coding => "coding",
            Self::Codex => "codex",
            Self::Full => "full",
            Self::Safe => "safe",
        }
    }

    fn config_body(self) -> &'static str {
        match self {
            Self::Coding | Self::Full => CODING_PROFILE_CONFIG,
            Self::Codex => CODEX_PROFILE_CONFIG,
            Self::Safe => SAFE_PROFILE_CONFIG,
        }
    }

    fn config_body_for_init(self) -> String {
        match self {
            Self::Coding | Self::Full => {
                let profile_body = strip_profile_include(self.config_body())
                    .trim_start()
                    .replace(
                        "../../configs/prompts/direct-patch.md",
                        DIRECT_PATCH_PROMPT_FILE,
                    );
                format!("{}\n\n{}", PROVIDER_PROFILE_CONFIG.trim_end(), profile_body)
            }
            Self::Codex => format!(
                "include = \"{CODEX_RUNTIME_FILE}\"\n\n{}\n\n{}",
                PROVIDER_PROFILE_CONFIG.trim_end(),
                CODEX_PROFILE_CONFIG.trim_start()
            ),
            Self::Safe => self.config_body().to_owned(),
        }
    }

    /// Файлы, на которые ссылается config profile; кладутся рядом с ним.
    fn support_files(self, config_dir: &Path) -> Result<Vec<(&'static str, String)>> {
        Ok(match self {
            Self::Codex => vec![
                (CODEX_RUNTIME_FILE, CODEX_RUNTIME_CONFIG.to_owned()),
                (CODEX_BEHAVIOR_FILE, codex_behavior_for_init(config_dir)?),
                (CODEX_COMPONENTS_FILE, CODEX_COMPONENTS_CONFIG.to_owned()),
                (
                    CODEX_PEER_RUNTIME_FILE,
                    CODEX_PEER_RUNTIME_CONFIG.to_owned(),
                ),
                (
                    CODEX_EXPLORE_PEER_FILE,
                    CODEX_EXPLORE_PEER_CONFIG.to_owned(),
                ),
                (CODEX_CODER_PEER_FILE, CODEX_CODER_PEER_CONFIG.to_owned()),
                (CODEX_PROMPT_FILE, CODEX_DEFAULT_PROMPT.to_owned()),
                (CODEX_EXPLORE_PROMPT_FILE, CODEX_EXPLORE_PROMPT.to_owned()),
                (CODEX_CODER_PROMPT_FILE, CODEX_CODER_PROMPT.to_owned()),
                (
                    CODEX_EXPLORE_CONFIG_FILE,
                    codex_child_config_for_init(CODEX_EXPLORE_PEER_FILE),
                ),
                (
                    CODEX_CODER_CONFIG_FILE,
                    codex_child_config_for_init(CODEX_CODER_PEER_FILE),
                ),
            ],
            Self::Coding | Self::Full => {
                vec![(DIRECT_PATCH_PROMPT_FILE, DIRECT_PATCH_PROMPT.to_owned())]
            }
            Self::Safe => Vec::new(),
        })
    }
}

fn codex_child_config_for_init(role_fragment: &str) -> String {
    format!(
        "include = [\n  \"{CODEX_PEER_RUNTIME_FILE}\",\n  \"{role_fragment}\",\n]\n\n{}",
        PROVIDER_PROFILE_CONFIG.trim_end()
    )
}

fn codex_behavior_for_init(config_dir: &Path) -> Result<String> {
    let root = fs::canonicalize(config_dir)?;
    let mut doc = CODEX_BEHAVIOR_CONFIG.parse::<toml_edit::DocumentMut>()?;
    let roles = doc["agent_control"]["roles"]
        .as_array_of_tables_mut()
        .context("generated Codex runtime requires peer roles")?;
    for role in roles.iter_mut() {
        let filename = match role["config"].as_str() {
            Some("codex-explore") => CODEX_EXPLORE_CONFIG_FILE,
            Some("codex-coder") => CODEX_CODER_CONFIG_FILE,
            other => bail!("unexpected generated peer config: {other:?}"),
        };
        let path = root.join(filename);
        role["config"] = toml_edit::value(path.to_str().context("peer config path is not UTF-8")?);
    }
    Ok(doc.to_string())
}

pub(crate) fn parse_init_command(task: &[String]) -> Result<Option<InitProfile>> {
    match task {
        [command] if command == "init" => Ok(Some(InitProfile::Coding)),
        [command, profile] if command == "init" => match profile.as_str() {
            "coding" => Ok(Some(InitProfile::Coding)),
            "codex" => Ok(Some(InitProfile::Codex)),
            "full" => Ok(Some(InitProfile::Full)),
            "safe" => Ok(Some(InitProfile::Safe)),
            other => bail!("unknown init profile '{other}', expected coding, codex, full, or safe"),
        },
        [command, ..] if command == "init" => {
            bail!("usage: proteus init [coding|codex|full|safe]")
        }
        _ => Ok(None),
    }
}

pub(crate) fn run_init(profile: InitProfile, explicit_config: Option<&Path>) -> Result<()> {
    let config_path = explicit_config
        .map(init_config_path_from_arg)
        .or_else(AppConfig::default_user_config_path)
        .ok_or_else(|| anyhow::anyhow!("could not resolve default config path"))?;
    if !proteus_core::core::config_selection(&config_path)?.is_empty() {
        bail!("init requires a config file or directory, not an inline agent selection");
    }
    let destination = init_destination_path(&config_path, profile);
    if let Some(parent) = destination.parent() {
        fs::create_dir_all(parent)?;
    }
    let body = profile.config_body_for_init();
    if destination
        .extension()
        .is_some_and(|extension| extension == "json")
    {
        let value: toml::Value = toml::from_str(&body).context("parse generated profile")?;
        fs::write(&destination, serde_json::to_vec_pretty(&value)?)?;
    } else {
        fs::write(&destination, body)?;
    }
    let config_dir = destination.parent().unwrap_or_else(|| Path::new("."));
    for (relative, body) in profile.support_files(config_dir)? {
        let path = config_dir.join(relative);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&path, body)?;
    }

    println!(
        "Initialized config from the {} preset: {}",
        profile.preset_name(),
        destination.display()
    );
    if let Some(warning) = mixed_config_files_warning(&destination) {
        println!("warning: {warning}");
    }
    println!("Next: proteus doctor");
    Ok(())
}

pub(crate) fn init_config_path_from_arg(path: &Path) -> PathBuf {
    AppConfig::named_config_destination_path(path).unwrap_or_else(|| path.to_path_buf())
}

fn strip_profile_include(config: &str) -> &str {
    // Примеры в examples/configs/ include-ят packaged provider config по
    // относительному пути от репо; init инлайнит provider profile вместо
    // include, поэтому префикс просто отрезается.
    if let Some(rest) =
        config.strip_prefix("include = \"../../configs/proteus.provider.example.toml\"")
    {
        rest
    } else {
        config
    }
}

pub(crate) fn init_destination_path(config_path: &Path, _profile: InitProfile) -> PathBuf {
    if is_config_file_path(config_path) {
        config_path.to_path_buf()
    } else {
        config_path.join(INIT_CONFIG_FILE)
    }
}

pub(crate) fn is_config_file_path(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|extension| extension.to_str()),
        Some("toml" | "json")
    )
}

pub(crate) fn single_config_file_for_warning(config_path: Option<&Path>) -> Option<PathBuf> {
    let path = config_path?;
    if is_config_file_path(path) {
        return (path.file_name().and_then(|name| name.to_str()) == Some(INIT_CONFIG_FILE))
            .then(|| path.to_path_buf());
    }
    Some(path.join(INIT_CONFIG_FILE)).filter(|path| path.exists())
}

pub(crate) fn mixed_config_files_warning(config_file: &Path) -> Option<String> {
    if config_file.file_name().and_then(|name| name.to_str()) != Some(INIT_CONFIG_FILE) {
        return None;
    }
    let siblings = sibling_config_files(config_file);
    let (first, rest) = siblings.split_first()?;
    let mut warning = format!("config dir also contains {}", first.display());
    for path in rest {
        write!(warning, ", {}", path.display()).expect("writing to a String cannot fail");
    }
    write!(
        warning,
        ". Proteus loads every .toml/.json file when given the directory; move old files away or pass --config {} to load only this file.",
        config_file.display()
    )
    .expect("writing to a String cannot fail");
    Some(warning)
}

fn sibling_config_files(config_file: &Path) -> Vec<PathBuf> {
    let Some(parent) = config_file.parent() else {
        return Vec::new();
    };
    let config_name = config_file.file_name();
    let mut files = fs::read_dir(parent)
        .ok()
        .into_iter()
        .flat_map(|entries| entries.flatten())
        .map(|entry| entry.path())
        .filter(|path| {
            // Ask the filesystem only about candidate names. is_file still
            // follows symlinks, as it did before.
            is_config_file_path(path) && path.file_name() != config_name && path.is_file()
        })
        .collect::<Vec<_>>();
    files.sort();
    files
}
