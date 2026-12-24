use std::{
    collections::BTreeSet,
    path::{Component, Path, PathBuf},
};

use serde_json::{Value, json};

use crate::domain::ToolCall;

use super::AppApprovalPreview;

mod files;
use files::{ExistingPreview, existing_preview_content};

#[cfg(test)]
mod tests;

const APPROVAL_PREVIEW_BODY_LIMIT: usize = 20_000;

pub(super) fn approval_preview_for(call: &ToolCall, cwd: &Path) -> Option<AppApprovalPreview> {
    match call.name.as_str() {
        "apply_patch" => approval_preview_for_apply_patch(call, cwd),
        "write_file" => approval_preview_for_write_file(call, cwd),
        "shell" => approval_preview_for_shell(call, cwd),
        _ => None,
    }
}

fn approval_preview_for_apply_patch(call: &ToolCall, cwd: &Path) -> Option<AppApprovalPreview> {
    let patch = call
        .args
        .get("patch")
        .and_then(Value::as_str)
        .or_else(|| call.args.get("input").and_then(Value::as_str))?;
    let workdir = match call.args.get("workdir") {
        Some(value) => cwd.join(value.as_str()?),
        None => cwd.to_path_buf(),
    };
    // Resolve display paths without reading files or interpreting patch operations.
    // Invocation validates the directory; preview retains its requested spelling.
    let affected_files = affected_files_from_internal_patch(patch)
        .into_iter()
        .map(|path| {
            let target = workdir.join(path);
            target
                .strip_prefix(cwd)
                .unwrap_or(&target)
                .display()
                .to_string()
        })
        .collect::<Vec<_>>();
    let summary = if affected_files.is_empty() {
        "Apply workspace patch".to_owned()
    } else if affected_files.len() == 1 {
        format!("Patch {}", affected_files[0])
    } else {
        format!("Patch {} files", affected_files.len())
    };

    Some(
        AppApprovalPreview::new("patch", "Patch preview", summary)
            .with_affected_files(affected_files)
            .with_body(truncate_preview_body(patch), "diff")
            .with_metadata(json!({
                "format": "proteus_internal_patch",
                "cwd": workdir.display().to_string(),
            })),
    )
}

fn approval_preview_for_write_file(call: &ToolCall, cwd: &Path) -> Option<AppApprovalPreview> {
    let path = call.args.get("path").and_then(Value::as_str)?;
    let content = call.args.get("content").and_then(Value::as_str)?;
    let target = preview_target_path(cwd, path);
    let existing = target
        .as_ref()
        .map(|target| existing_preview_content(cwd, target))
        .unwrap_or(ExistingPreview::Skipped("outside_workspace"));
    let operation = match &existing {
        ExistingPreview::Text(_) => "overwrite",
        ExistingPreview::Missing => "create",
        ExistingPreview::Skipped(_) => "write",
    };
    let summary = match operation {
        "overwrite" => format!("Overwrite {path} ({} bytes)", content.len()),
        "create" => format!("Create {path} ({} bytes)", content.len()),
        _ => format!("Write {path} ({} bytes)", content.len()),
    };
    let skipped = match &existing {
        ExistingPreview::Skipped(reason) => Some(*reason),
        _ => None,
    };
    let (body, language) = match existing {
        ExistingPreview::Text(existing) => (simple_line_diff(path, &existing, content), "diff"),
        ExistingPreview::Skipped("outside_workspace") | ExistingPreview::Missing => {
            (truncate_preview_body(content), "text")
        }
        ExistingPreview::Skipped(reason) => {
            let mut preview = PreviewBody::default();
            preview.push("Existing content was not read: ");
            preview.push(reason);
            preview.push(".\n\nProposed content:\n");
            preview.push(content);
            (preview.finish(), "text")
        }
    };

    Some(
        AppApprovalPreview::new("write_file", "File write preview", summary)
            .with_affected_files(vec![path.to_owned()])
            .with_body(body, language)
            .with_metadata(json!({
                "operation": operation,
                "path": path,
                "target": target.as_ref().map(|target| target.display().to_string()),
                "workspace_scoped": target.is_some(),
                "bytes": content.len(),
                "existing_preview_skipped": skipped,
            })),
    )
}

fn approval_preview_for_shell(call: &ToolCall, cwd: &Path) -> Option<AppApprovalPreview> {
    let command = call.args.get("command").and_then(Value::as_str)?;
    Some(
        AppApprovalPreview::new(
            "command",
            "Command preview",
            format!("Run shell command in {}", cwd.display()),
        )
        .with_body(truncate_preview_body(command), "shell")
        .with_metadata(json!({
            "cwd": cwd.display().to_string(),
            "cache_scope": "exact_command",
        })),
    )
}

fn preview_target_path(cwd: &Path, path: &str) -> Option<PathBuf> {
    let base = std::fs::canonicalize(cwd).ok()?;
    let path = Path::new(path);
    let relative = if path.is_absolute() {
        path.strip_prefix(&base).ok()?
    } else {
        path
    };
    Some(base.join(safe_preview_relative_path(relative)?))
}

fn safe_preview_relative_path(path: &Path) -> Option<PathBuf> {
    let mut safe = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => safe.push(part),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    if safe.as_os_str().is_empty() {
        None
    } else {
        Some(safe)
    }
}

fn affected_files_from_internal_patch(patch: &str) -> BTreeSet<&str> {
    let mut files = BTreeSet::new();
    for line in patch.lines() {
        for prefix in [
            "*** Add File:",
            "*** Update File:",
            "*** Delete File:",
            "*** Move to:",
        ] {
            if let Some(path) = line.strip_prefix(prefix) {
                let path = path.trim();
                if !path.is_empty() {
                    files.insert(path);
                }
            }
        }
    }
    files
}

fn simple_line_diff(path: &str, old: &str, new: &str) -> String {
    let mut diff = PreviewBody::default();
    if old == new {
        diff.push("No content change for ");
        diff.push(path);
        return diff.finish();
    }

    for part in ["--- ", path, "\n+++ ", path, "\n@@\n"] {
        diff.push(part);
    }
    // A single proposed line can be many MiB while the preview is capped.
    // Completed proposed lines emit at least their byte length (also for
    // CRLF). If the final retained line can still be visible, its retained
    // prefix exceeds the entire old input, so it cannot be mistaken for an
    // unchanged line. Keep UTF-8 slack before taking the bounded view.
    let scan_end = old.len().saturating_add(APPROVAL_PREVIEW_BODY_LIMIT + 4);
    let new = &new[..new.floor_char_boundary(scan_end)];
    let (mut old, mut new) = (old.lines(), new.lines());
    while !diff.truncated {
        match (old.next(), new.next()) {
            (Some(old), Some(new)) if old == new => diff.line(" ", old),
            (Some(old), Some(new)) => {
                diff.line("-", old);
                diff.line("+", new);
            }
            (Some(old), None) => diff.line("-", old),
            (None, Some(new)) => diff.line("+", new),
            (None, None) => break,
        }
    }
    diff.finish()
}

#[derive(Default)]
struct PreviewBody {
    prefix: String,
    truncated: bool,
}

impl PreviewBody {
    fn push(&mut self, text: &str) {
        // Each fragment is valid UTF-8. Once the first scalar does not fit,
        // later fragments cannot contribute to the visible prefix.
        if !self.truncated {
            let remaining = APPROVAL_PREVIEW_BODY_LIMIT - self.prefix.len();
            self.truncated = text.len() > remaining;
            self.prefix
                .push_str(&text[..text.floor_char_boundary(remaining)]);
        }
    }

    fn line(&mut self, prefix: &str, line: &str) {
        self.push(prefix);
        self.push(line);
        self.push("\n");
    }

    fn finish(self) -> String {
        if self.truncated {
            mark_truncated(&self.prefix)
        } else {
            self.prefix
        }
    }
}

fn truncate_preview_body(body: &str) -> String {
    if body.len() <= APPROVAL_PREVIEW_BODY_LIMIT {
        return body.to_owned();
    }
    mark_truncated(&body[..body.floor_char_boundary(APPROVAL_PREVIEW_BODY_LIMIT)])
}

fn mark_truncated(prefix: &str) -> String {
    format!("{prefix}\n\n[approval preview truncated to {APPROVAL_PREVIEW_BODY_LIMIT} bytes]")
}

#[cfg(test)]
#[test]
fn large_proposed_line_keeps_the_exact_visible_approval_diff() {
    let cwd = tempfile::tempdir().unwrap();
    std::fs::write(cwd.path().join("note"), "keep\r\nold\r\n").unwrap();
    let text = "é🦀".repeat(20_000);
    let call = ToolCall::new(
        crate::domain::new_call_id(),
        "write_file",
        json!({"path": "note", "content": format!("keep\r\n{text}\r\nnot visible")}),
    );
    let preview = approval_preview_for(&call, cwd.path()).unwrap();
    let header = "--- note\n+++ note\n@@\n keep\n-old\n+";
    let visible = text.floor_char_boundary(APPROVAL_PREVIEW_BODY_LIMIT - header.len());
    assert_eq!(
        preview.body.unwrap(),
        mark_truncated(&format!("{header}{}", &text[..visible]))
    );
}
