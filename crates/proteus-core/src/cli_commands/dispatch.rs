use super::*;
use crate::cli_doctor::SessionScope;
use crate::cli_init::{InitProfile, parse_init_command};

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
    let command = match task.first().map(String::as_str) {
        Some("init") => parse_init_command(task)?.map(CliCommand::Init),
        Some("modules") if is_modules_list_command(task) => Some(CliCommand::ModulesList),
        Some("modules") => bail!("usage: proteus [options] modules list"),
        Some("tools") if is_tools_list_command(task) => Some(CliCommand::ToolsList),
        Some("tools") => bail!("usage: proteus [options] tools list"),
        Some("eval") => parse_eval_report_command(task)?.map(CliCommand::EvalReport),
        Some("replay") => Some(CliCommand::PromptReplay(
            parse_prompt_replay_command(task)?
                .ok_or_else(|| anyhow::anyhow!("{}", prompt_replay_usage()))?,
        )),
        Some("inspect") => {
            if let Some(format) = parse_inspect_plan_command(task)? {
                Some(CliCommand::InspectPlan(format))
            } else {
                parse_inspect_topology_command(task)?.map(CliCommand::InspectTopology)
            }
        }
        Some("doctor") => match &task[1..] {
            [] => Some(CliCommand::Doctor(SessionScope::Workspace)),
            [flag] if flag == "--all-sessions" => Some(CliCommand::Doctor(SessionScope::All)),
            _ => bail!("usage: proteus [options] doctor [--all-sessions]"),
        },
        Some("tui") => match &task[1..] {
            [] => Some(CliCommand::Tui(proteus_tui::Start::New)),
            [flag] if matches!(flag.as_str(), "-c" | "--continue") => {
                Some(CliCommand::Tui(proteus_tui::Start::Latest))
            }
            [flag, id] if matches!(flag.as_str(), "-s" | "--session") => {
                Some(CliCommand::Tui(proteus_tui::Start::session(id)?))
            }
            [flag] if matches!(flag.as_str(), "-h" | "--help") => Some(CliCommand::TuiHelp),
            _ => bail!("{}", crate::cli_tui::HELP),
        },
        Some("server") if task == ["server", "http", "--managed-stdio"] => {
            Some(CliCommand::ManagedHttp)
        }
        Some("server") if is_app_server_stdio_command(task) => Some(CliCommand::ServerStdio),
        Some("server") if task == ["server", "acp"] => Some(CliCommand::ServerAcp),
        Some("server") => {
            let command = parse_app_server_http_command(task)?;
            match command {
                Some(config) => Some(CliCommand::ServerHttp(config)),
                None => bail!(
                    "usage: proteus [options] server stdio | server acp | server http [http-options]\n\
                     Global options must precede the command, for example: proteus --new-session server stdio"
                ),
            }
        }
        _ => Some(CliCommand::Task),
    };
    command.ok_or_else(|| anyhow::anyhow!("invalid command"))
}
