use std::path::{Path, PathBuf};

pub(super) fn paths_equal(left: &Path, right: &Path) -> bool {
    match (std::fs::canonicalize(left), std::fs::canonicalize(right)) {
        (Ok(left), Ok(right)) => left == right,
        _ => left == right,
    }
}

/// Resolve a config's physical identity, retaining a not-yet-created suffix.
pub(super) fn config_file_identity(path: &Path) -> std::io::Result<Option<PathBuf>> {
    let absolute = std::path::absolute(crate::core::physical_config_path(path))?;
    Ok(absolute.ancestors().find_map(|ancestor| {
        std::fs::canonicalize(ancestor)
            .ok()
            .map(|root| root.join(absolute.strip_prefix(ancestor).expect("ancestor")))
    }))
}
