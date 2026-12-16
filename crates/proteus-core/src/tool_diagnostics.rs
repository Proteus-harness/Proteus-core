//! Stable display labels shared by the CLI and app-server diagnostics.

use proteus_contracts::domain::ToolSafety;

pub(crate) fn missing_enabled_tool_message(name: &str) -> String {
    format!("tools.enabled contains {name}, but no registered tool provides it")
}

pub(crate) fn tool_safety_label(safety: &ToolSafety) -> &'static str {
    match safety {
        ToolSafety::ReadOnly => "ReadOnly",
        ToolSafety::WritesFiles => "WritesFiles",
        ToolSafety::RunsCommands => "RunsCommands",
        ToolSafety::Network => "Network",
        ToolSafety::Dangerous => "Dangerous",
    }
}
