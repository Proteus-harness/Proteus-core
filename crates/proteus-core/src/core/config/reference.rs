//! Physical config source and inline child selection share one stable reference.
//! Only the reserved `#agent=` suffix has special meaning; other `#` paths stay
//! ordinary file names. The selector uses JSON pointer escaping for role names.
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde_json::Value;

const MARKER: &str = "#agent=";

pub fn physical_config_path(path: &Path) -> PathBuf {
    physical_source(path).to_path_buf()
}

// An inline selector is a suffix: reading the source never needs a new path.
pub(super) fn physical_source(path: &Path) -> &Path {
    path.to_str()
        .and_then(|path| path.split_once(MARKER))
        .map_or(path, |(file, _)| Path::new(file))
}

pub fn config_selection(path: &Path) -> Result<Vec<String>> {
    let Some((file, pointer)) = path.to_str().and_then(|path| path.split_once(MARKER)) else {
        return Ok(Vec::new());
    };
    if file.is_empty() || !pointer.starts_with('/') {
        bail!("inline agent config reference must be FILE#agent=/ROLE");
    }
    pointer[1..]
        .split('/')
        .map(|token| {
            let mut value = String::new();
            let mut chars = token.chars();
            while let Some(ch) = chars.next() {
                if ch != '~' {
                    value.push(ch);
                } else {
                    value.push(match chars.next() {
                        Some('0') => '~',
                        Some('1') => '/',
                        _ => bail!("invalid JSON pointer escape in inline agent config reference"),
                    });
                }
            }
            if value.trim().is_empty() {
                bail!("inline agent config reference must name every selected role");
            }
            Ok(value)
        })
        .collect()
}

pub fn config_reference(parent: &Path, role: &str) -> Result<PathBuf> {
    with_config_selection(parent.to_owned(), [role])
}

/// Attach decoded roles after a caller resolves the physical source. An empty
/// selection leaves even a non-UTF-8 path untouched.
pub(crate) fn with_config_selection(
    mut parent: PathBuf,
    roles: impl IntoIterator<Item = impl AsRef<str>>,
) -> Result<PathBuf> {
    for (depth, role) in roles.into_iter().enumerate() {
        let role = role.as_ref();
        if role.trim().is_empty() {
            bail!("inline agent role name must not be empty");
        }
        if depth == 0 {
            // Valid pointer escapes have one spelling, so retain an existing
            // pointer instead of decoding and re-encoding its roles each time.
            let nested = !config_selection(&parent)?.is_empty();
            let text = parent
                .to_str()
                .context("inline agent config source must have a UTF-8 path")?;
            if text.is_empty() {
                bail!("inline agent config reference must name its source file");
            }
            if !nested {
                parent.as_mut_os_string().push(MARKER);
            }
        }
        let path = parent.as_mut_os_string();
        path.push("/");
        path.push(role.replace('~', "~0").replace('/', "~1"));
    }
    Ok(parent)
}

pub fn selected_config_value_mut<'a>(
    mut source: &'a mut Value,
    selection: &[String],
) -> Result<&'a mut Value> {
    for name in selection {
        source = inline_config_mut(selected_role_mut(source, name)?, name)?;
    }
    Ok(source)
}

pub(super) fn selected_role_mut<'a>(source: &'a mut Value, name: &str) -> Result<&'a mut Value> {
    let roles = source
        .get_mut("agent_control")
        .and_then(|control| control.get_mut("roles"))
        .and_then(Value::as_array_mut)
        .with_context(|| format!("inline agent role {name:?} was not found"))?;
    let mut matching = roles
        .iter_mut()
        .filter(|role| role.get("name").and_then(Value::as_str) == Some(name));
    let role = matching
        .next()
        .with_context(|| format!("inline agent role {name:?} was not found"))?;
    if matching.next().is_some() {
        bail!("duplicate inline agent role {name:?}");
    }
    Ok(role)
}

pub(super) fn inline_config_mut<'a>(role: &'a mut Value, name: &str) -> Result<&'a mut Value> {
    role.get_mut("config")
        .filter(|config| config.is_object())
        .with_context(|| format!("agent role {name:?} must contain an inline config object"))
}
