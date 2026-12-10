use std::fmt::Write;

use anyhow::Result;
use proteus_contracts::model_standard::TokenUsage;

use proteus_core::core::{
    AppConfig, ModuleCatalog, PromptReplayOptions, PromptReplayOutcomeSummary, PromptReplayReport,
    replay_prompt,
};

use crate::cli_commands::PromptReplayCommand;

pub(crate) async fn run_prompt_replay(
    config: &AppConfig,
    cwd: &std::path::Path,
    command: PromptReplayCommand,
) -> Result<String> {
    let model_config = config.active_model_config()?;
    let catalog = ModuleCatalog::from_config(config)?;
    let adapter = catalog.build_model_adapter(&model_config, cwd)?;
    let storage = proteus_core::core::configured_session_storage(config, cwd)?;
    let report = replay_prompt(
        storage,
        command.source,
        adapter,
        PromptReplayOptions {
            exchange_id: command.exchange_id,
            allow_hosted_tools: command.allow_hosted_tools,
        },
    )
    .await?;
    render_prompt_replay_report(&report, command.json)
}

pub(crate) fn render_prompt_replay_report(
    report: &PromptReplayReport,
    json: bool,
) -> Result<String> {
    if json {
        return serde_json::to_string_pretty(report).map_err(Into::into);
    }
    Ok(render_human_report(report))
}

fn render_human_report(report: &PromptReplayReport) -> String {
    let mut output = format!(
        "Prompt replay report\nSource: {}\nSession: {}\nExecution: {}\nExchange: {}\n\
         Thread: {}\nTurn: {}\nRecorded model: {}/{}\nReplay model: {}/{} (adapter={})",
        report.source.journal_path.display(),
        report.source.session_id,
        report.source.execution_id,
        report.source.exchange_id,
        report
            .source
            .thread_id
            .map(|id| id.to_string())
            .unwrap_or_else(|| "detached".to_owned()),
        report
            .source
            .turn_id
            .map(|id| id.to_string())
            .unwrap_or_else(|| "detached".to_owned()),
        report.recorded_model.provider,
        report.recorded_model.model,
        report.replay_model.provider,
        report.replay_model.model,
        report.replay_adapter,
    );
    output.push_str("\nRecorded outcome: ");
    append_outcome(&mut output, &report.recorded_outcome);
    output.push_str("\nReplay outcome: ");
    append_outcome(&mut output, &report.replay_outcome);

    write!(
        output,
        "\nUsage: recorded={}, replay={}\nText equal: {}\n\
         Local tool calls: recorded={}, replay={}\nHosted activities: recorded={}, replay={}\n\
         Citations: recorded={}, replay={}\nDuration: {} ms",
        token_usage_label(report.usage.recorded.as_ref()),
        token_usage_label(report.usage.replay.as_ref()),
        match report.text_equal {
            Some(true) => "yes",
            Some(false) => "no",
            None => "unavailable",
        },
        report.local_tool_calls.recorded,
        report.local_tool_calls.replay,
        report.hosted_activities.recorded,
        report.hosted_activities.replay,
        report.citations.recorded,
        report.citations.replay,
        report.duration_ms,
    )
    .expect("writing to a String cannot fail");

    if !report.request_hosted_tools.is_empty() {
        output.push_str("\nProvider-hosted tools in request: ");
        append_names(&mut output, &report.request_hosted_tools);
        output.push_str(if report.hosted_tools_allowed {
            " (opt-in=enabled)"
        } else {
            " (opt-in=disabled)"
        });
    }
    for (label, names) in [
        (
            "\nRecorded local tool calls: ",
            &report.local_tool_call_names.recorded,
        ),
        (
            "\nReplay local tool calls (not executed): ",
            &report.local_tool_call_names.replay,
        ),
    ] {
        if !names.is_empty() {
            output.push_str(label);
            append_names(&mut output, names);
        }
    }
    if let Some(text) = report
        .replay_outcome
        .text
        .as_deref()
        .filter(|text| !text.is_empty())
    {
        const LABEL: &str = "\nReplay text:\n";
        // This can be much larger than the report header. Grow once and
        // copy it directly from the outcome, never through a temporary line.
        output.reserve_exact(LABEL.len() + text.len());
        output.push_str(LABEL);
        output.push_str(text);
    }
    output
}

fn append_outcome(output: &mut String, outcome: &PromptReplayOutcomeSummary) {
    output.push_str(outcome.status.as_str());
    if let Some(finish_reason) = &outcome.finish_reason {
        output.push_str(" (finish_reason=");
        output.push_str(finish_reason);
        output.push(')');
    }
    if let Some(error) = &outcome.error {
        output.push_str(": ");
        output.push_str(error);
    }
}

fn append_names(output: &mut String, names: &[String]) {
    if let Some((first, rest)) = names.split_first() {
        output.push_str(first);
        for name in rest {
            output.push_str(", ");
            output.push_str(name);
        }
    }
}

fn token_usage_label(usage: Option<&TokenUsage>) -> String {
    usage.map_or_else(
        || "unavailable".to_owned(),
        |usage| {
            format!(
                "input:{} output:{}",
                usage.input_tokens, usage.output_tokens
            )
        },
    )
}
