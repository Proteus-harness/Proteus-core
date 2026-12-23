use std::{
    borrow::Cow,
    io::{self, IsTerminal, Write},
    path::PathBuf,
    time::Duration,
};

use anyhow::{Result, bail};
use clap::{Parser, ValueEnum};
use proteus_contracts::{
    contracts::ToolRegistry,
    domain::{AgentOutput, ModuleManifest, PermissionMode, SessionId},
};
use proteus_core::app_server::{http::run_http_app_server, stdio::run_stdio_app_server};
use proteus_core::core::{
    AgentControlRuntime, AppConfig, AssemblyPlan, ModuleCatalog, ModuleEpoch, TopologyBuildInput,
    TopologySnapshot, TopologyWarning, build_topology_snapshot, register_provider_hosted_tools,
    render_assembly_plan, render_topology_map, render_topology_markdown, render_topology_mermaid,
    render_topology_runtime_mermaid, render_topology_runtime_path, render_topology_table,
};
use tokio::time::sleep;

// Every request builds and drops large JSON trees next to small rows that live
// for the whole chat. glibc cannot return a page while one such row remains on
// it; jemalloc keeps sizes on separate pages, and its background thread
// releases the free ones. One arena suits these mostly sequential processes.
#[cfg(all(target_os = "linux", target_env = "gnu", target_arch = "x86_64"))]
mod allocator {
    #[global_allocator]
    static ALLOCATOR: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

    // jemalloc reads this C string pointer before main.
    #[allow(non_upper_case_globals)]
    #[unsafe(export_name = "_rjem_malloc_conf")]
    pub static malloc_conf: Option<&'static std::ffi::c_char> = Some(unsafe {
        &*c"narenas:1,lg_tcache_max:8,dirty_decay_ms:200,muzzy_decay_ms:0,background_thread:true"
            .as_ptr()
    });
}

mod cli_app;
mod cli_commands;
mod cli_doctor;
mod cli_init;
mod cli_prompt_replay;
mod cli_tui;
mod diagnostic_table;
mod tool_diagnostics;

use cli_app::CliAppClient;
#[cfg(test)]
use cli_commands::parse_app_server_http_command;
use cli_commands::{CliCommand, InspectPlanFormat, InspectTopologyFormat, parse_cli_command};
use cli_doctor::run_doctor;
use cli_init::run_init;
use cli_prompt_replay::run_prompt_replay;
use tool_diagnostics::tool_safety_label;

#[cfg(test)]
use cli_doctor::{
    DoctorFindings, check_external_commands, check_model_config,
    check_module_config_tool_references, check_timeout_ms, format_timeout_ms,
};
#[cfg(test)]
use cli_init::{
    INIT_CONFIG_FILE, InitProfile, init_config_path_from_arg, init_destination_path,
    mixed_config_files_warning, single_config_file_for_warning,
};
#[cfg(test)]
use proteus_contracts::domain::ToolSafety;
#[cfg(test)]
use std::path::Path;

#[derive(Debug, Parser)]
#[command(
    name = "proteus",
    author,
    version,
    long_version = concat!(env!("CARGO_PKG_VERSION"), " (", env!("PROTEUS_BUILD_COMMIT"), ")"),
    about = "Proteus",
    after_help = "Полноэкранный терминальный клиент — proteus [OPTIONS] tui. Справка — proteus tui --help."
)]
struct Cli {
    #[arg(long)]
    config: Option<PathBuf>,
    #[arg(long)]
    cwd: Option<PathBuf>,
    #[arg(long)]
    resume_session: Option<PathBuf>,
    /// Всегда стартовать свежую session вместо resume последней workspace
    /// session (используется subagent process runner-ом для детей).
    #[arg(long)]
    new_session: bool,
    /// Durable immediate parent; only valid for a fresh process subagent.
    #[arg(long, requires = "new_session", conflicts_with = "resume_session")]
    parent_session_id: Option<SessionId>,
    #[arg(short, long)]
    interactive: bool,
    #[arg(long)]
    plan: bool,
    #[arg(long = "auto")]
    auto_mode: bool,
    #[arg(long, value_enum)]
    permission_mode: Option<CliPermissionMode>,
    #[arg(trailing_var_arg = true)]
    task: Vec<String>,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum CliPermissionMode {
    Plan,
    Normal,
    #[value(name = "full_access")]
    FullAccess,
    Auto,
}

impl From<CliPermissionMode> for PermissionMode {
    fn from(value: CliPermissionMode) -> Self {
        match value {
            CliPermissionMode::Plan => Self::Plan,
            CliPermissionMode::Normal => Self::Normal,
            CliPermissionMode::Auto => Self::Auto,
            CliPermissionMode::FullAccess => Self::FullAccess,
        }
    }
}

fn validate_parent_session(cli: &Cli, command: &CliCommand) -> Result<()> {
    anyhow::ensure!(
        cli.parent_session_id.is_none()
            || (matches!(command, CliCommand::ServerStdio) && !cli.interactive),
        "--parent-session-id is only valid with --new-session server stdio"
    );
    Ok(())
}

fn main() -> Result<()> {
    #[cfg(not(all(target_os = "linux", target_env = "gnu", target_arch = "x86_64")))]
    proteus_module_sdk::process_memory::initialize_history();
    #[cfg(unix)]
    if let Some(result) = proteus_core::aggregate_execution::internal_worker() {
        return result;
    }
    run_cli()
}

#[tokio::main(worker_threads = 2)]
async fn run_cli() -> Result<()> {
    let cli = Cli::parse();
    let command = parse_cli_command(&cli.task)?;
    validate_parent_session(&cli, &command)?;
    if matches!(command, CliCommand::TuiHelp) {
        println!("{}", cli_tui::HELP);
        return Ok(());
    }
    if let CliCommand::Tui(start) = command {
        anyhow::ensure!(
            matches!(start, proteus_tui::Start::New)
                || (!cli.new_session && cli.resume_session.is_none()),
            "Не сочетайте -s или -c с --new-session и --resume-session"
        );
        anyhow::ensure!(
            !cli.interactive,
            "usage: proteus [options] tui (без --interactive)"
        );
        anyhow::ensure!(
            io::stdin().is_terminal() && io::stdout().is_terminal(),
            "proteus tui требует интерактивный терминал для stdin и stdout"
        );
    }
    if let CliCommand::Init(profile) = command {
        return run_init(profile, cli.config.as_deref());
    }
    if matches!(command, CliCommand::ModulesList) {
        let config = AppConfig::load(cli.config.as_deref()).await?;
        let catalog = proteus_core::core::ModuleCatalog::from_config(&config)?;
        println!("{}", render_module_list(&catalog.into_manifests()));
        return Ok(());
    }
    if let CliCommand::EvalReport(path) = command {
        let config = AppConfig::load(cli.config.as_deref()).await?;
        let cwd = cli.cwd.clone().unwrap_or(std::env::current_dir()?);
        let storage = proteus_core::core::configured_session_storage(&config, &cwd)?;
        let report = proteus_core::core::read_eval_report(storage, path)?;
        println!("{}", render_eval_report(&report));
        return Ok(());
    }
    let config_path = AppConfig::resolve_config_path(cli.config.as_deref()).await?;
    let cwd = match cli.cwd {
        Some(ref cwd) => cwd.clone(),
        None => std::env::current_dir()?,
    };
    if let CliCommand::Doctor(scope) = command {
        return run_doctor(cli.config.as_deref(), config_path.as_deref(), &cwd, scope).await;
    }

    let mut config = AppConfig::load(cli.config.as_deref()).await?;
    if let CliCommand::PromptReplay(command) = command {
        println!("{}", run_prompt_replay(&config, &cwd, command).await?);
        return Ok(());
    }
    let permission_mode = resolve_permission_mode(&cli, config.permissions.mode)?;
    config.permissions.mode = permission_mode;
    if cli.new_session && cli.resume_session.is_some() {
        anyhow::bail!("--new-session conflicts with --resume-session");
    }
    if let CliCommand::InspectPlan(format) = command {
        let (plan, _) = resolve_cli_assembly(config, config_path.as_deref(), &cwd)?;
        println!("{}", render_inspect_plan(&plan, format)?);
        plan.ensure_valid()?;
        return Ok(());
    }
    if let CliCommand::InspectTopology(format) = command {
        let snapshot = build_cli_topology(config, config_path.as_deref(), &cwd)?;
        println!("{}", render_inspect_topology(&snapshot, format)?);
        return Ok(());
    }
    if matches!(command, CliCommand::ToolsList) {
        let (plan, catalog) = resolve_cli_assembly(config, config_path.as_deref(), &cwd)?;
        plan.ensure_valid()?;
        let registry = build_tool_registry_for_listing(&plan, &catalog)?;
        println!("{}", render_tool_list(&registry));
        return Ok(());
    }
    if let CliCommand::Tui(start) = command {
        // The terminal launcher keeps the selected mode, not the loaded profile.
        drop(config);
        return cli_tui::run(
            config_path.as_deref(),
            &cwd,
            cli.resume_session.as_deref(),
            start,
            permission_mode,
        )
        .await;
    }
    if matches!(command, CliCommand::ManagedHttp) {
        return cli_tui::serve(
            config,
            cwd,
            config_path,
            cli.resume_session,
            cli.new_session,
        )
        .await;
    }
    if matches!(command, CliCommand::ServerAcp) {
        if cli.resume_session.is_some() || cli.new_session || cli.interactive {
            bail!(
                "ACP sessions are managed by the client; omit --resume-session, --new-session and --interactive"
            );
        }
        return proteus_core::app_server::acp::run_acp_server(config, config_path).await;
    }
    if matches!(command, CliCommand::ServerStdio) {
        return run_stdio_app_server(
            config,
            cwd,
            config_path,
            cli.resume_session,
            cli.new_session,
            cli.parent_session_id,
        )
        .await;
    }
    if let CliCommand::ServerHttp(http_config) = command {
        return run_http_app_server(
            config,
            cwd,
            config_path,
            cli.resume_session,
            cli.new_session,
            http_config,
        )
        .await;
    }

    // The stdio child loads and owns the runtime profile.
    drop(config);
    let mut client = CliAppClient::launch(
        config_path.as_deref(),
        &cwd,
        cli.resume_session.as_deref(),
        permission_mode,
    )
    .await?;
    let result = if cli.interactive || cli.task.is_empty() {
        run_repl(&mut client).await
    } else {
        client
            .send(cli.task.join(" "))
            .await
            .map(|output| println!("{}", output.text))
    };
    // Shut down even on failure, keeping the original error if both fail.
    let shutdown = client.shutdown().await;
    result.and(shutdown)
}

fn render_module_list(manifests: &[ModuleManifest]) -> String {
    // Only the capability list needs formatting before the table's two passes.
    let capabilities = manifests
        .iter()
        .map(|manifest| match manifest.capabilities.as_slice() {
            [] => Cow::Borrowed(""),
            [capability] => Cow::Borrowed(capability.as_str()),
            many => Cow::Owned(many.join(",")),
        })
        .collect::<Vec<_>>();
    let rows = manifests.iter().zip(&capabilities).map(|(manifest, caps)| {
        [
            manifest.kind.as_str(),
            manifest.id.as_str(),
            caps.as_ref(),
            manifest.description.as_deref().unwrap_or_default(),
        ]
    });
    let mut out = String::new();
    diagnostic_table::write_table(
        &mut out,
        ["kind", "id", "capabilities", "description"],
        rows,
    );
    out
}

fn build_tool_registry_for_listing(
    plan: &AssemblyPlan,
    catalog: &ModuleCatalog,
) -> Result<ToolRegistry> {
    build_inspection_tool_registry(plan.config(), catalog, plan.cwd(), None)
}

fn build_inspection_tool_registry(
    config: &AppConfig,
    catalog: &ModuleCatalog,
    cwd: &std::path::Path,
    mut warnings: Option<&mut Vec<TopologyWarning>>,
) -> Result<ToolRegistry> {
    let control = inspection_step(
        &mut warnings,
        "build agent control",
        AgentControlRuntime::from_config(&config.agent_control),
    )?
    .unwrap_or_else(AgentControlRuntime::disabled);

    let discover_hosted = || -> Result<_> {
        let Some(selected) = config.selected_model_config()? else {
            return Ok(None);
        };
        let model = catalog.build_model_adapter(&selected, cwd)?;
        Ok(Some((
            model.id().into_owned(),
            model.provider_hosted_tools(&selected.model_ref())?,
        )))
    };

    // Topology reports provider errors even if building the registry later
    // fails. Listing and doctor must stop at the first registry error instead.
    let discovered = if warnings.is_some() {
        Some(
            inspection_step(&mut warnings, "build model-hosted tools", discover_hosted())?
                .flatten(),
        )
    } else {
        None
    };
    let mut tools = catalog.build_tools_for_inspection(config, cwd)?;
    inspection_step(
        &mut warnings,
        "register agent-control tools",
        control.register_tools(&mut tools, config.runtime.workflow_timeout_ms),
    )?;
    let hosted = match discovered {
        Some(hosted) => hosted,
        None => discover_hosted()?,
    };
    if let Some((source, specs)) = hosted {
        inspection_step(
            &mut warnings,
            "register model-hosted tools",
            register_provider_hosted_tools(&mut tools, &source, specs),
        )?;
    }
    Ok(tools)
}

fn inspection_step<T>(
    warnings: &mut Option<&mut Vec<TopologyWarning>>,
    action: &str,
    result: Result<T>,
) -> Result<Option<T>> {
    match (result, warnings) {
        (Err(error), Some(warnings)) => {
            warnings.push(TopologyWarning::error(format!(
                "inspect could not {action}: {error:#}"
            )));
            Ok(None)
        }
        (result, _) => result.map(Some),
    }
}

fn build_cli_topology(
    config: AppConfig,
    config_path: Option<&std::path::Path>,
    cwd: &std::path::Path,
) -> Result<TopologySnapshot> {
    let (plan, catalog) = resolve_cli_assembly(config, config_path, cwd)?;
    let mut extra_warnings = Vec::new();
    let tool_entries = match build_inspection_tool_registry(
        plan.config(),
        &catalog,
        cwd,
        Some(&mut extra_warnings),
    ) {
        Ok(tools) => tools.entries(),
        Err(error) => {
            // In diagnostic mode only absence of the registry itself is fatal.
            extra_warnings.push(TopologyWarning::error(format!(
                "inspect could not build ToolRegistry: {error:#}"
            )));
            Vec::new()
        }
    };
    Ok(build_topology_snapshot(TopologyBuildInput {
        plan: &plan,
        tools: &tool_entries,
        module_epoch: ModuleEpoch::initial(),
        permission_mode: plan.permission_mode,
        extra_warnings,
    }))
}

fn resolve_cli_assembly(
    config: AppConfig,
    config_path: Option<&std::path::Path>,
    cwd: &std::path::Path,
) -> Result<(AssemblyPlan, ModuleCatalog)> {
    let catalog = ModuleCatalog::from_config(&config)?;
    let plan = AssemblyPlan::resolve(config, config_path, cwd.to_path_buf(), &catalog)?;
    Ok((plan, catalog))
}

fn render_inspect_plan(plan: &AssemblyPlan, format: InspectPlanFormat) -> Result<String> {
    match format {
        InspectPlanFormat::Text => Ok(render_assembly_plan(plan)),
        InspectPlanFormat::Json => serde_json::to_string_pretty(plan).map_err(Into::into),
    }
}

fn render_inspect_topology(
    snapshot: &TopologySnapshot,
    format: InspectTopologyFormat,
) -> Result<String> {
    match format {
        InspectTopologyFormat::Table => Ok(render_topology_table(snapshot)),
        InspectTopologyFormat::Json => serde_json::to_string_pretty(snapshot).map_err(Into::into),
        InspectTopologyFormat::Markdown => Ok(render_topology_markdown(snapshot)),
        InspectTopologyFormat::Runtime => Ok(render_topology_runtime_path(snapshot)),
        InspectTopologyFormat::RuntimeMermaid => Ok(render_topology_runtime_mermaid(snapshot)),
        InspectTopologyFormat::Map => Ok(render_topology_map(snapshot)),
        InspectTopologyFormat::Mermaid => Ok(render_topology_mermaid(snapshot)),
    }
}

fn render_tool_list(registry: &ToolRegistry) -> String {
    let mut rows = registry
        .iter()
        .map(|entry| {
            let spec = entry.tool.spec();
            [
                Cow::Owned(spec.name),
                Cow::Owned(entry.source.label()),
                Cow::Borrowed(tool_safety_label(&spec.safety)),
                spec.timeout_ms
                    .map_or(Cow::Borrowed("-"), |ms| Cow::Owned(ms.to_string())),
                Cow::Owned(spec.description),
            ]
        })
        .collect::<Vec<_>>();
    // A live spec can change its name. Match registry entry order without
    // retaining schemas or metadata while sorting the projected rows.
    rows.sort_by(|left, right| left[0].cmp(&right[0]).then_with(|| left[1].cmp(&right[1])));

    render_table(
        ["name", "source", "safety", "timeout_ms", "description"],
        &rows,
    )
}

fn render_eval_report(report: &proteus_core::core::EvalReport) -> String {
    use std::fmt::Write as _;

    let status = if report.succeeded() {
        "success"
    } else {
        "failed"
    };
    let mut text = format!(
        "Eval report: {}\n\
         Status: {status}\n\
         Journal records: {}\n\
         Turns: started={}, finished={}, failed={}\n\
         Model calls: {}, tool calls: {} (failures={})\n\
         Approvals: requested={}, resolved={}, approved={}, denied={}\n\
         Tokens: estimated_input={}, provider_input={}, provider_output={}",
        report.journal_path.display(),
        report.records,
        report.turns_started,
        report.turns_finished,
        report.turns_failed,
        report.model_calls,
        report.tool_calls,
        report.tool_failures,
        report.approvals_requested,
        report.approvals_resolved,
        report.approvals_approved,
        report.approvals_denied,
        report.estimated_input_tokens,
        report.provider_input_tokens,
        report.provider_output_tokens,
    );
    if let Some(duration_ms) = report.duration_ms {
        write!(text, "\nDuration: {duration_ms} ms").expect("writing to a String cannot fail");
    }
    text.push_str("\nChanged files: ");
    if let Some((first, rest)) = report.changed_files.split_first() {
        text.push_str(first);
        for path in rest {
            text.push_str(", ");
            text.push_str(path);
        }
    } else {
        text.push_str("none");
    }
    if let Some(reason) = &report.failure_reason {
        write!(text, "\nFailure reason: {reason}").expect("writing to a String cannot fail");
    }
    text
}

fn render_table<const N: usize>(headers: [&str; N], rows: &[[impl AsRef<str>; N]]) -> String {
    let mut out = String::new();
    let rows = rows.iter().map(|row| row.each_ref().map(AsRef::as_ref));
    diagnostic_table::write_table(&mut out, headers, rows);
    out
}

fn resolve_permission_mode(cli: &Cli, configured: PermissionMode) -> Result<PermissionMode> {
    let selected = [
        cli.plan.then_some(PermissionMode::Plan),
        cli.auto_mode.then_some(PermissionMode::Auto),
        cli.permission_mode.map(Into::into),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>();

    if selected.len() > 1 {
        bail!("use only one of --plan, --auto, or --permission-mode");
    }

    Ok(selected.into_iter().next().unwrap_or(configured))
}

async fn run_repl(client: &mut CliAppClient) -> Result<()> {
    let config = client.config_summary().await?;
    println!("{}", repl_header(&config)?);
    let tty_composer = io::stdin().is_terminal() && io::stdout().is_terminal();
    let (mut configured_model, mut footer) = initial_footer(config)?;

    loop {
        print_composer_prompt(&footer, tty_composer)?;

        let mut input = String::new();
        let bytes = io::stdin().read_line(&mut input)?;
        if tty_composer {
            clear_composer_footer()?;
        }
        if bytes == 0 {
            println!();
            break;
        }

        let input = input.trim();
        if input.is_empty() {
            continue;
        }

        if matches!(input, "/exit" | "/quit") {
            break;
        }
        let prompt = if input.starts_with('/') && !input.starts_with("//") {
            match client.execute_command(input.to_owned()).await {
                Ok(proteus_contracts::app_protocol::commands::CommandOutput::Display { text }) => {
                    println!("{text}");
                    (configured_model, footer) = initial_footer(client.config_summary().await?)?;
                    continue;
                }
                Ok(proteus_contracts::app_protocol::commands::CommandOutput::Prompt { text }) => {
                    text
                }
                Err(error) => {
                    eprintln!("error: {error:#}");
                    continue;
                }
            }
        } else {
            input
                .strip_prefix("//")
                .map(|rest| format!("/{rest}"))
                .unwrap_or_else(|| input.to_owned())
        };
        match run_with_spinner(client, prompt, tty_composer).await {
            Ok(output) => {
                print_assistant_output(&output.text, tty_composer).await?;
                footer = footer_from_output(&configured_model, &output);
            }
            Err(error) => eprintln!("error: {error:#}"),
        }
    }

    Ok(())
}

async fn run_with_spinner(
    client: &mut CliAppClient,
    input: String,
    tty_composer: bool,
) -> Result<AgentOutput> {
    let run = client.send(input);
    tokio::pin!(run);

    if !tty_composer {
        return run.await;
    }

    let frames = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
    let mut frame = 0usize;
    loop {
        tokio::select! {
            result = &mut run => {
                clear_current_line()?;
                return result;
            }
            _ = sleep(Duration::from_millis(120)) => {
                print!("\r\x1b[2K{} thinking", frames[frame % frames.len()]);
                io::stdout().flush()?;
                frame += 1;
            }
        }
    }
}

async fn print_assistant_output(text: &str, tty_composer: bool) -> Result<()> {
    if !tty_composer {
        println!("● {text}");
        return Ok(());
    }

    print!("● ");
    io::stdout().flush()?;

    for (chunk, paced) in assistant_output_chunks(text) {
        print!("{chunk}");
        if paced {
            io::stdout().flush()?;
            sleep(Duration::from_millis(8)).await;
        }
    }
    println!();
    io::stdout().flush()?;
    Ok(())
}

fn print_composer_prompt(footer: &str, tty_composer: bool) -> Result<()> {
    if !tty_composer {
        print!("❯ ");
        io::stdout().flush()?;
        return Ok(());
    }

    let separator = "─".repeat(composer_width(footer));
    print!("❯ \n{separator}\n  {footer}\x1b[2A\r\x1b[2C");
    io::stdout().flush()?;
    Ok(())
}

fn clear_composer_footer() -> Result<()> {
    print!("\r\x1b[2K\x1b[1B\r\x1b[2K\x1b[1A\r");
    io::stdout().flush()?;
    Ok(())
}

fn clear_current_line() -> Result<()> {
    print!("\r\x1b[2K");
    io::stdout().flush()?;
    Ok(())
}

fn composer_width(footer: &str) -> usize {
    footer.chars().count().max(72)
}

#[path = "main/repl_render.rs"]
mod repl_render;
use repl_render::{assistant_output_chunks, footer_from_output, initial_footer, repl_header};

#[cfg(test)]
#[path = "main_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/support/model.rs"]
mod test_model;
