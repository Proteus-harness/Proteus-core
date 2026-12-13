use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use proteus_session_semantics::workspace_name;

pub fn encode_workspace_path(path: &Path) -> Result<String> {
    let path = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    if !path.is_absolute() {
        bail!("workspace path must be absolute: {}", path.display());
    }

    let components = path.components().filter_map(|component| match component {
        Component::RootDir | Component::CurDir => None,
        Component::Normal(part) => Some(part.to_str().ok_or_else(|| {
            anyhow!(
                "workspace path contains a non-UTF-8 component: {}",
                path.display()
            )
        })),
        Component::ParentDir | Component::Prefix(_) => Some(Err(anyhow!(
            "unsupported workspace path: {}",
            path.display()
        ))),
    });
    workspace_name::encode(components, path.as_os_str().len())
}

pub fn decode_workspace_path(encoded: &str) -> Result<PathBuf> {
    let mut path = PathBuf::from("/");
    workspace_name::visit_components(encoded, |encoded_part, part| {
        let mut components = Path::new(part).components();
        if !matches!(components.next(), Some(Component::Normal(_))) || components.next().is_some() {
            bail!("invalid encoded workspace path component {encoded_part:?}");
        }
        path.push(part);
        Ok(())
    })?;

    let canonical = std::fs::canonicalize(&path)
        .with_context(|| format!("encoded workspace path does not exist: {}", path.display()))?;
    let canonical_encoded = encode_workspace_path(&canonical)?;
    if canonical_encoded != encoded {
        bail!(
            "workspace directory name {encoded:?} is not canonical for {} (expected {canonical_encoded:?})",
            canonical.display()
        );
    }
    Ok(canonical)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_directory_name_round_trips_special_characters() {
        let root = tempfile::tempdir().expect("workspace root");
        let workspace = root.path().join("Проекты").join("моя игра|100%");
        std::fs::create_dir_all(&workspace).expect("workspace");

        let encoded = encode_workspace_path(&workspace).expect("encoded workspace");
        let decoded = decode_workspace_path(&encoded).expect("decoded workspace");

        assert!(encoded.ends_with("Проекты|моя%20игра%7C100%25"));
        assert_eq!(decoded, workspace);
    }

    #[test]
    fn decoder_rejects_noncanonical_and_missing_workspace_names() {
        let root = tempfile::tempdir().expect("workspace root");
        let encoded = encode_workspace_path(root.path()).expect("encoded workspace");
        let noncanonical = encoded.replace("tmp", "%74mp");

        let noncanonical_error =
            decode_workspace_path(&noncanonical).expect_err("noncanonical encoding");
        let missing_error = decode_workspace_path("definitely|missing|proteus|workspace")
            .expect_err("missing workspace");

        assert!(
            noncanonical_error
                .to_string()
                .contains("not canonically encoded")
        );
        assert!(missing_error.to_string().contains("does not exist"));
    }
}
