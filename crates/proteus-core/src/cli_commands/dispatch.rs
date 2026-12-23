use clap::ValueEnum;

use super::*;
use crate::cli_doctor::SessionScope;
use crate::cli_init::InitProfile;

pub(crate) enum CliCommand<'a> {
    Init(InitProfile),
    ModulesList,
    ToolsList,
    EvalReport(&'a str),
    PromptReplay(PromptReplayCommand),
    InspectPlan(InspectPlanFormat),
    InspectTopology(InspectTopologyFormat),
    Doctor(SessionScope),
    Tui(proteus_tui::Start<'a>),
    TuiHelp,
    ManagedHttp,
    ServerStdio,
    ServerAcp,
    ServerHttp(HttpServerConfig),
    Task,
}

/// Classify the entire command before loading config or launching any runtime.
/// Reserved command namespaces must never fall through to model inference.
pub(crate) fn parse_cli_command(task: &[String]) -> Result<CliCommand<'_>> {
    Ok(match task.first().map(String::as_str) {
        Some("init") => CliCommand::Init(match &task[1..] {
            [] => InitProfile::Coding,
            [profile] => InitProfile::from_str(profile, false).map_err(|_| {
                anyhow::anyhow!(
                    "unknown init profile '{profile}', expected coding, codex, full, or safe"
                )
            })?,
            _ => bail!("usage: proteus init [coding|codex|full|safe]"),
        }),
        Some("modules") if task == ["modules", "list"] => CliCommand::ModulesList,
        Some("modules") => bail!("usage: proteus [options] modules list"),
        Some("tools") if task == ["tools", "list"] => CliCommand::ToolsList,
        Some("tools") => bail!("usage: proteus [options] tools list"),
        Some("eval") => match &task[1..] {
            [command, path] if command == "report" => CliCommand::EvalReport(path),
            _ => bail!("usage: proteus eval report <session-dir-or-journal-path>"),
        },
        Some("replay") => match &task[1..] {
            [command, args @ ..] if command == "prompt" => {
                CliCommand::PromptReplay(parse_prompt_replay_args(args)?)
            }
            _ => bail!("{PROMPT_REPLAY_USAGE}"),
        },
        Some("inspect") => parse_inspect(&task[1..])?,
        Some("doctor") => match &task[1..] {
            [] => CliCommand::Doctor(SessionScope::Workspace),
            [flag] if flag == "--all-sessions" => CliCommand::Doctor(SessionScope::All),
            _ => bail!("usage: proteus [options] doctor [--all-sessions]"),
        },
        Some("tui") => match &task[1..] {
            [] => CliCommand::Tui(proteus_tui::Start::New),
            [flag] if matches!(flag.as_str(), "-c" | "--continue") => {
                CliCommand::Tui(proteus_tui::Start::Latest)
            }
            [flag, id] if matches!(flag.as_str(), "-s" | "--session") => {
                CliCommand::Tui(proteus_tui::Start::session(id)?)
            }
            [flag] if matches!(flag.as_str(), "-h" | "--help") => CliCommand::TuiHelp,
            _ => bail!("{}", crate::cli_tui::HELP),
        },
        Some("server") if task == ["server", "http", "--managed-stdio"] => CliCommand::ManagedHttp,
        Some("server") if task == ["server", "stdio"] => CliCommand::ServerStdio,
        Some("server") if task == ["server", "acp"] => CliCommand::ServerAcp,
        Some("server") => match parse_app_server_http_command(task)? {
            Some(config) => CliCommand::ServerHttp(config),
            None => bail!(
                "usage: proteus [options] server stdio | server acp | server http [http-options]\n\
                 Global options must precede the command, for example: proteus --new-session server stdio"
            ),
        },
        _ => CliCommand::Task,
    })
}

fn parse_inspect(args: &[String]) -> Result<CliCommand<'_>> {
    const USAGE: &str = "usage: proteus inspect [topology] [--format table|json|markdown|runtime|runtime-mermaid|map|mermaid]";
    match args {
        [] => Ok(CliCommand::InspectTopology(InspectTopologyFormat::Markdown)),
        [command, args @ ..] if command == "plan" => parse_inspect_format(
            args,
            InspectPlanFormat::Text,
            "usage: proteus inspect plan [--format text|json]",
            inspect_plan_format_value,
        )
        .map(CliCommand::InspectPlan),
        [command, args @ ..] if command == "topology" => parse_inspect_format(
            args,
            InspectTopologyFormat::Markdown,
            USAGE,
            inspect_topology_format_value,
        )
        .map(CliCommand::InspectTopology),
        _ => bail!("{USAGE}"),
    }
}
