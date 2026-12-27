use std::{path::Path, sync::Arc, time::Duration};

use anyhow::{Result, bail};
use async_trait::async_trait;
use rmcp::model::ContentBlock;
use serde_json::{Value, json};

use crate::{
    contracts::{Tool, ToolContext, ToolRegistry, ToolSource},
    core::ConfiguredMcpServerConfig,
    domain::{ToolCall, ToolContent, ToolResult, ToolSpec},
    process_adapters::mcp_server_process_spec,
};

mod client;
mod discovery;
mod transport;

use client::McpStdioHost;

#[cfg(test)]
use discovery::DiscoveredMcpTool;

const DEFAULT_MCP_RESPONSE_LIMIT_BYTES: usize = 20_000;

#[derive(Clone)]
struct McpTool {
    spec: ToolSpec,
    remote_tool: String,
    host: Arc<McpStdioHost>,
}

impl McpTool {
    fn new(spec: ToolSpec, remote_tool: String, host: Arc<McpStdioHost>) -> Self {
        Self {
            spec,
            remote_tool,
            host,
        }
    }
}

#[async_trait]
impl Tool for McpTool {
    fn spec(&self) -> ToolSpec {
        self.spec.clone()
    }

    fn display_spec(&self) -> std::borrow::Cow<'_, ToolSpec> {
        std::borrow::Cow::Borrowed(&self.spec)
    }

    async fn invoke(&self, call: &ToolCall, ctx: ToolContext) -> Result<ToolResult> {
        if ctx.cancellation.is_cancelled() {
            bail!("tool call canceled");
        }

        let host = Arc::clone(&self.host);
        let remote_tool = self.remote_tool.clone();
        let args = call.args.clone();
        let timeout = self
            .spec
            .timeout_ms
            .map(Duration::from_millis)
            .unwrap_or_else(|| host.timeout());

        let result = host
            .call_tool(remote_tool, args, timeout, ctx.cancellation)
            .await?;
        let is_error = result.is_error.unwrap_or(false);
        let (content_text, images) =
            project_mcp_content(result.structured_content.as_ref(), result.content)?;
        let error = is_error.then(|| content_text.clone());
        let mut metadata = json!({
            "tool": call.name,
            "executor": "mcp",
            "remote_tool": self.remote_tool,
        });
        // Text projection has finished borrowing this tree. Move it instead
        // of asking the JSON macro to serialize an owned Value by reference.
        metadata["structured_content"] = result.structured_content.unwrap_or(Value::Null);
        Ok(ToolResult::new(
            call.id.clone(),
            !is_error,
            content_text,
            images,
            error,
            metadata,
        ))
    }
}

/// Discovers enabled MCP servers and registers their tools with MCP provenance.
/// Server discovery failures remain visible in the returned server states.
pub fn register_mcp_tools(
    registry: &mut ToolRegistry,
    mcp_servers: &[ConfiguredMcpServerConfig],
    cwd: &Path,
) -> Result<Vec<proteus_contracts::app_protocol::addons::AppMcpServerState>> {
    use proteus_contracts::app_protocol::addons::AppMcpServerState;
    let mut states = Vec::new();
    let mut names = std::collections::BTreeSet::new();
    for server in mcp_servers {
        if !names.insert(&server.name) {
            bail!("duplicate MCP server name: {}", server.name);
        }
        let mut state = AppMcpServerState {
            name: server.name.clone(),
            enabled: server.enabled,
            tools: vec![],
            error: None,
        };
        if !server.enabled {
            states.push(state);
            continue;
        }
        let discovered = (|| {
            let host = mcp_server_host(server, cwd)?;
            let tools = discovery::mcp_tools_from_list(server, host.list_tools()?)?;
            Ok::<_, anyhow::Error>((host, tools))
        })();
        let (host, discovered) = match discovered {
            Ok(value) => value,
            Err(error) => {
                state.error = Some(format!("{error:#}"));
                states.push(state);
                continue;
            }
        };
        for discovered_tool in discovered {
            state.tools.push(discovered_tool.spec.name.clone());
            registry.register_with_source(
                ToolSource::Mcp {
                    server: server.name.clone(),
                },
                McpTool::new(
                    discovered_tool.spec,
                    discovered_tool.remote_tool,
                    Arc::clone(&host),
                ),
            )?;
        }
        states.push(state);
    }
    Ok(states)
}

fn mcp_server_host(server: &ConfiguredMcpServerConfig, cwd: &Path) -> Result<Arc<McpStdioHost>> {
    let spec = mcp_server_process_spec(server, cwd)?;
    Ok(Arc::new(McpStdioHost::new(
        spec,
        server.protocol_version.clone(),
        Duration::from_millis(server.timeout_ms.unwrap_or(30_000)),
        server
            .max_response_bytes
            .unwrap_or(DEFAULT_MCP_RESPONSE_LIMIT_BYTES),
    )?))
}

fn project_mcp_content(
    structured: Option<&Value>,
    items: Vec<ContentBlock>,
) -> Result<(String, Vec<ToolContent>)> {
    // Structured content replaces the text projection, not the image payloads.
    let structured = structured.filter(|content| !content.is_null());
    let mut output = String::new();
    let mut images = Vec::new();
    let mut first = true;
    for item in items {
        match item {
            ContentBlock::Image(image) => images.push(ToolContent::Image {
                mime_type: image.mime_type,
                data: image.data,
            }),
            item if structured.is_none() => {
                let text = match item {
                    ContentBlock::Text(text) => text.text,
                    other => serde_json::to_string(&other)?,
                };
                if first {
                    output = text;
                    first = false;
                } else {
                    output.push('\n');
                    output.push_str(&text);
                }
            }
            _ => {}
        }
    }
    // An MCP structured response may also carry a full text fallback. Drop
    // the discarded blocks before allocating a second rendered copy.
    if let Some(structured) = structured {
        output = serde_json::to_string(structured)?;
    }
    Ok((output, images))
}

#[cfg(test)]
fn discover_mcp_tools(
    server: &ConfiguredMcpServerConfig,
    cwd: &Path,
) -> Result<Vec<DiscoveredMcpTool>> {
    discovery::mcp_tools_from_list(server, mcp_server_host(server, cwd)?.list_tools()?)
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    use crate::domain::{ProcessEnvironmentConfig, ToolSafety};

    use super::*;

    #[test]
    fn mcp_discovery_times_out_when_server_is_silent() {
        let cwd = tempfile::tempdir().expect("temp dir");
        let server = ConfiguredMcpServerConfig {
            enabled: true,
            cwd: None,
            max_response_bytes: None,
            name: "silent".to_owned(),
            command: "sh".to_owned(),
            args: vec!["-c".to_owned(), "sleep 5".to_owned()],
            environment: ProcessEnvironmentConfig::default(),
            sandbox: Default::default(),
            protocol_version: "2024-11-05".to_owned(),
            safety: ToolSafety::ReadOnly,
            supports_parallel_tool_calls: false,
            timeout_ms: Some(100),
            metadata: Value::Null,
        };
        let started = std::time::Instant::now();

        let error =
            discover_mcp_tools(&server, cwd.path()).expect_err("silent MCP server must time out");

        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(error.to_string().contains("within 100ms"), "{error}");
    }
}
