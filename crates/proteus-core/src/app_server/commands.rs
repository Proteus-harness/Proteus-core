//! Shared command catalog and interpretation. No module-specific algorithms.
use super::{AppRememberResult, AppServerHandle, StdioRequest, to_payload};
use crate::domain::{ToolCall, new_call_id};
use anyhow::{Result, anyhow, ensure};
use proteus_contracts::app_protocol::commands::{
    CommandKind, CommandOutput, UserCommand, parse_command,
};
use serde_json::{Value, json};

const REMEMBER_COMMAND: &str = "remember";
const REMEMBER_TOOL: &str = "remember_fact";

const BUILTINS: &[(&str, &str, &str)] = &[
    ("help", "Показать доступные команды", ""),
    ("status", "Показать настройки текущей сессии", ""),
    ("history", "Показать размер истории", ""),
    ("clear", "Очистить историю текущей сессии", ""),
    ("usage", "Показать расход токенов", ""),
    (
        REMEMBER_COMMAND,
        "Сохранить факт или предпочтение",
        "[fact|preference] TEXT",
    ),
    ("model", "Показать или выбрать модель", "[MODEL]"),
    (
        "mode",
        "Показать или выбрать режим разрешений",
        "[normal|plan|full_access]",
    ),
];

impl AppServerHandle {
    // Only commands with identical session effects and replies belong here. Each
    // transport still decides which requests to admit, schedule or notify about.
    // Keep ReloadTools separate: its large future would also bloat spawned commands.
    pub(super) async fn dispatch_command(&self, request: StdioRequest) -> Result<Option<Value>> {
        match request {
            StdioRequest::CommandCatalog { .. } => {
                self.command_catalog().await.and_then(to_payload)
            }
            StdioRequest::ExecuteCommand { id, text } => {
                self.execute_command(id, &text).await.and_then(to_payload)
            }
            StdioRequest::Remember { id, kind, content } => {
                self.remember(id, kind, content).await.and_then(to_payload)
            }
            StdioRequest::EditQueuedMessage {
                message_id, text, ..
            } => self
                .edit_queued_user_message(message_id, text)
                .await
                .map(|_| None),
            StdioRequest::DeleteQueuedMessage { message_id, .. } => self
                .delete_queued_user_message(message_id)
                .await
                .map(|_| None),
            StdioRequest::Approval {
                approval_id,
                approved,
                note,
                cache,
                ..
            } => self
                .respond_approval(&approval_id, approved, note, cache)
                .await
                .map(|_| None),
            StdioRequest::UserInput {
                request_id,
                response,
                ..
            } => self
                .respond_user_input(&request_id, response)
                .await
                .map(|_| None),
            StdioRequest::Cancel { target_id, .. } => {
                self.cancel_run(&target_id).await.map(|_| None)
            }
            StdioRequest::ClearHistory { .. } => self.clear_history().await.map(|_| None),
            StdioRequest::UsageSummary { .. } => self.usage_snapshot().await.and_then(to_payload),
            StdioRequest::HistorySummary { .. } => to_payload(self.history_summary().await),
            StdioRequest::SetModel { model, .. } => {
                self.set_model_name(model.clone()).await?;
                let config = self.config_summary().await;
                Ok(Some(
                    [("model", Value::String(model)), ("config", config)]
                        .into_iter()
                        .collect(),
                ))
            }
            StdioRequest::SetReasoningEffort { effort, .. } => self
                .set_reasoning_effort(effort.clone())
                .await
                .map(|_| Some(json!({ "effort": effort }))),
            StdioRequest::SetReasoningEnabled { enabled, .. } => self
                .set_reasoning_enabled(enabled)
                .await
                .map(|_| Some(json!({ "enabled": enabled }))),
            StdioRequest::ConfigSummary { .. } => Ok(Some(self.config_summary().await)),
            // Own stdio command admission here; HTTP keeps its separate route allowlist.
            StdioRequest::Send { .. }
            | StdioRequest::NewSession { .. }
            | StdioRequest::SetPermissionMode { .. }
            | StdioRequest::SetModelConfiguration { .. }
            | StdioRequest::ReloadTools { .. }
            | StdioRequest::Shutdown { .. } => Err(anyhow!("expected a command request")),
        }
    }

    async fn remember(
        &self,
        id: Option<String>,
        kind: String,
        content: String,
    ) -> Result<AppRememberResult> {
        let call = ToolCall::new(
            new_call_id(),
            REMEMBER_TOOL,
            serde_json::json!({"kind": kind, "content": content}),
        );
        let result = self.run_tool_call(id, call).await?;
        ensure!(
            result.ok,
            "{REMEMBER_TOOL} failed: {}",
            result.error.unwrap_or(result.output)
        );
        Ok(AppRememberResult::new(kind, content))
    }

    pub async fn command_catalog(&self) -> Result<Vec<UserCommand>> {
        let (commands, has_remember_tool) = self.validated_command_catalog().await?;
        Ok(advertised_commands(commands, has_remember_tool))
    }

    // Validate all reserved names even when their optional service is absent.
    // Availability here is discovery only; execution still uses normal policy.
    async fn validated_command_catalog(&self) -> Result<(Vec<UserCommand>, bool)> {
        let mut commands = BUILTINS
            .iter()
            .map(|(name, description, arguments)| UserCommand {
                name: (*name).into(),
                description: (*description).into(),
                arguments: (*arguments).into(),
                kind: CommandKind::Service,
                source: "host".into(),
            })
            .collect::<Vec<_>>();
        let has_remember_tool = {
            let snapshot = self.runtime.snapshot().await;
            let tools = &snapshot.registry.tools;
            commands.extend(
                tools
                    .iter_user_commands()
                    .map(|(command, tool)| UserCommand {
                        name: command.name,
                        description: command.description,
                        arguments: command.arguments,
                        kind: CommandKind::Tool,
                        source: format!("tool:{tool}"),
                    }),
            );
            tools.get(REMEMBER_TOOL).is_some()
        };
        let config = self.authored_profile().await;
        config.validate_commands()?;
        for (name, command) in &config.commands {
            commands.push(UserCommand {
                name: name.clone(),
                description: command.description.clone(),
                arguments: "[ARGUMENTS]".into(),
                kind: CommandKind::Prompt,
                source: "profile".into(),
            });
        }
        drop(config);
        commands.sort_by(|a, b| a.name.cmp(&b.name));
        // Diagnose reserved client names in lexical order, before duplicates.
        for name in ["exit", "quit"] {
            ensure!(
                command_position(&commands, name).is_none(),
                "command /{name} is reserved for the client"
            );
        }
        for pair in commands.windows(2) {
            ensure!(
                pair[0].name != pair[1].name,
                "duplicate command: /{}",
                pair[0].name
            );
        }
        Ok((commands, has_remember_tool))
    }

    pub async fn execute_command(&self, id: Option<String>, text: &str) -> Result<CommandOutput> {
        let (name, args) = parse_command(text)?;
        let (catalog, has_remember_tool) = self.validated_command_catalog().await?;
        let kind = command_position(&catalog, name)
            .map(|i| catalog[i].kind)
            .ok_or_else(|| anyhow!("unknown command: /{name}"))?;
        if matches!(name, "help" | "status" | "history" | "clear" | "usage") {
            ensure!(args.is_empty(), "/{name} does not accept arguments");
            if name == "help" {
                let commands = advertised_commands(catalog, has_remember_tool);
                return Ok(CommandOutput::Display {
                    text: render_command_help(&commands),
                });
            }
        }
        // Only /help needs descriptions; unrelated actions may await a service.
        drop(catalog);
        match kind {
            CommandKind::Prompt => {
                let config = self.authored_profile().await;
                let prompt = &config
                    .commands
                    .get(name)
                    .ok_or_else(|| anyhow!("command configuration changed"))?
                    .prompt;
                let text = prompt.replace("$ARGUMENTS", args);
                ensure!(
                    !text.trim().is_empty(),
                    "prompt command /{name} produced an empty message"
                );
                return Ok(CommandOutput::Prompt { text });
            }
            CommandKind::Tool => {
                let result = self
                    .run_module_command(id, name.to_owned(), args.to_owned())
                    .await?;
                ensure!(
                    result.ok,
                    "{}",
                    result.error.as_deref().unwrap_or(&result.output)
                );
                return Ok(CommandOutput::Display {
                    text: result.output,
                });
            }
            CommandKind::Service => {}
        }
        let text = match name {
            "status" => self.config_status_text().await?,
            "history" => format!("messages: {}", self.history_summary().await.messages),
            "clear" => {
                self.clear_history().await?;
                "История очищена".into()
            }
            "usage" => match self.runtime.session_store() {
                Some(store) => {
                    store
                        .clone()
                        .project_usage(|usage| serde_json::to_string_pretty(usage.as_ref()))
                        .await??
                }
                None => "null".to_owned(),
            },
            "model" => {
                if !args.is_empty() {
                    self.set_model_name(args.to_owned()).await?;
                }
                serde_json::to_string_pretty(&self.config_summary().await)?
            }
            "mode" => {
                if !args.is_empty() {
                    let mode = match args {
                        "normal" => crate::domain::PermissionMode::Normal,
                        "plan" => crate::domain::PermissionMode::Plan,
                        "auto" => crate::domain::PermissionMode::Auto,
                        "full_access" => crate::domain::PermissionMode::FullAccess,
                        _ => return Err(anyhow!("usage: /mode [normal|plan|full_access]")),
                    };
                    self.set_permission_mode(mode).await?;
                }
                serde_json::to_string_pretty(&self.config_summary().await)?
            }
            REMEMBER_COMMAND => {
                ensure!(!args.is_empty(), "usage: /remember [fact|preference] TEXT");
                let (kind, content) = match args.split_once(char::is_whitespace) {
                    Some((kind, rest)) if matches!(kind, "fact" | "preference") => {
                        (kind, rest.trim())
                    }
                    _ => ("fact", args),
                };
                ensure!(!content.is_empty(), "remember content is empty");
                let result = self.remember(id, kind.into(), content.into()).await?;
                format!("stored ({}): {}", result.kind, result.content)
            }
            _ => unreachable!(),
        };
        Ok(CommandOutput::Display { text })
    }
}

// The catalog is sorted by name before validation, lookup or display.
fn command_position(sorted: &[UserCommand], name: &str) -> Option<usize> {
    sorted
        .binary_search_by(|command| command.name.as_str().cmp(name))
        .ok()
}

fn advertised_commands(
    mut commands: Vec<UserCommand>,
    has_remember_tool: bool,
) -> Vec<UserCommand> {
    if !has_remember_tool && let Some(i) = command_position(&commands, REMEMBER_COMMAND) {
        commands.remove(i);
    }
    commands
}

fn render_command_help(catalog: &[UserCommand]) -> String {
    const DESCRIPTION_SEPARATOR: &str = " — ";
    let line_bytes = catalog
        .iter()
        .map(|command| {
            command.name.len()
                + command.arguments.len()
                + command.description.len()
                + "/ ".len()
                + DESCRIPTION_SEPARATOR.len()
        })
        .sum::<usize>();
    let mut text = String::with_capacity(line_bytes + catalog.len().saturating_sub(1));
    for (index, command) in catalog.iter().enumerate() {
        if index > 0 {
            text.push('\n');
        }
        text.push('/');
        text.push_str(&command.name);
        text.push(' ');
        text.push_str(&command.arguments);
        text.push_str(DESCRIPTION_SEPARATOR);
        text.push_str(&command.description);
    }
    text
}
