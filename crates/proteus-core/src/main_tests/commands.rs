use super::*;
use crate::cli_commands::PromptReplayCommand;
use proteus_contracts::domain::ExchangeId;

fn args(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}

#[test]
fn permission_mode_cli_accepts_full_access_and_preserves_legacy_auto() {
    for (value, expected) in [
        ("full_access", PermissionMode::FullAccess),
        ("auto", PermissionMode::Auto),
    ] {
        let cli = Cli::try_parse_from(["proteus", "--permission-mode", value]).unwrap();
        assert_eq!(
            resolve_permission_mode(&cli, PermissionMode::Normal).unwrap(),
            expected
        );
    }
}

#[test]
fn cli_identity_matches_the_installed_release_binary() {
    let command = <Cli as clap::CommandFactory>::command();
    assert_eq!(command.get_name(), "proteus");
    assert_eq!(command.get_version(), Some(env!("CARGO_PKG_VERSION")));
}

#[test]
fn list_commands_dispatch_to_their_handlers() {
    assert!(matches!(
        parse_cli_command(&args(&["modules", "list"])).unwrap(),
        CliCommand::ModulesList
    ));
    assert!(matches!(
        parse_cli_command(&args(&["tools", "list"])).unwrap(),
        CliCommand::ToolsList
    ));
}

#[test]
fn inspect_topology_command_parses_default_and_formats() {
    use InspectTopologyFormat::*;
    let cases: &[(&[&str], InspectTopologyFormat)] = &[
        (&["inspect"], Markdown),
        (&["inspect", "topology"], Markdown),
        (&["inspect", "topology", "--format", "json"], Json),
        (&["inspect", "topology", "--format=map"], Map),
        (&["inspect", "topology", "--format=runtime"], Runtime),
        (
            &["inspect", "topology", "--format=runtime-mermaid"],
            RuntimeMermaid,
        ),
        (&["inspect", "topology", "--format=mermaid"], Mermaid),
    ];
    for &(arguments, expected) in cases {
        let CliCommand::InspectTopology(format) = parse_cli_command(&args(arguments)).unwrap()
        else {
            panic!("expected topology: {arguments:?}");
        };
        assert_eq!(format, expected, "{arguments:?}");
    }
    assert!(parse_cli_command(&args(&["inspect", "--format=json"])).is_err());
}

#[test]
fn inspect_plan_command_parses_text_and_json() {
    use InspectPlanFormat::*;
    let cases: &[(&[&str], InspectPlanFormat)] = &[
        (&["inspect", "plan"], Text),
        (&["inspect", "plan", "--format=json"], Json),
        (
            &["inspect", "plan", "--format", "json", "--format=table"],
            Text,
        ),
    ];
    for &(arguments, expected) in cases {
        let CliCommand::InspectPlan(format) = parse_cli_command(&args(arguments)).unwrap() else {
            panic!("expected plan: {arguments:?}");
        };
        assert_eq!(format, expected, "{arguments:?}");
    }
    assert!(parse_cli_command(&args(&["inspect", "plan", "--format=map"])).is_err());
}

#[test]
fn app_server_stdio_command_is_exact() {
    let cli = Cli::try_parse_from(["proteus", "--new-session", "server", "stdio"]).unwrap();
    assert!(cli.new_session);
    assert!(matches!(
        parse_cli_command(&cli.task).unwrap(),
        CliCommand::ServerStdio
    ));
    let prompt = Cli::try_parse_from(["proteus", "inspect this project"]).unwrap();
    assert!(matches!(
        parse_cli_command(&prompt.task).unwrap(),
        CliCommand::Task
    ));
}

#[test]
fn app_server_http_command_parses_defaults_and_bind_options() {
    let default_config = parse_app_server_http_command(&args(&["server", "http"]))
        .expect("parse")
        .expect("http command");
    assert_eq!(default_config.bind.to_string(), "127.0.0.1:8787");
    assert!(!default_config.require_session_token);
    assert!(!default_config.ready_stdout);
    let supervised =
        parse_app_server_http_command(&args(&["server", "http", "--port", "0", "--ready-stdout"]))
            .expect("parse")
            .expect("http command");
    assert_eq!(supervised.bind.port(), 0);
    assert!(supervised.ready_stdout);

    let custom_loopback_config = parse_app_server_http_command(&args(&[
        "server", "http", "--host", "::1", "--port", "9000",
    ]))
    .expect("parse")
    .expect("http command");
    assert_eq!(custom_loopback_config.bind.to_string(), "[::1]:9000");

    let external_token_config = parse_app_server_http_command(&args(&[
        "server", "http", "--host", "0.0.0.0", "--token", "secret",
    ]))
    .expect("parse")
    .expect("http command");
    assert_eq!(external_token_config.bind.to_string(), "0.0.0.0:8787");
    assert!(external_token_config.require_session_token);

    for host in ["0.0.0.0", "::", "192.0.2.1"] {
        let error = parse_app_server_http_command(&args(&["server", "http", "--host", host]))
            .expect_err("non-loopback bind without token must fail");
        assert!(
            error.to_string().contains("requires --token"),
            "unexpected error for {host}: {error}"
        );
    }

    assert!(
        parse_app_server_http_command(&args(&["server", "web"]))
            .expect("parse")
            .is_none()
    );
    assert!(parse_app_server_http_command(&args(&["server", "http", "--bad"])).is_err());
}

#[test]
fn doctor_command_accepts_only_explicit_session_scope() {
    use crate::cli_doctor::SessionScope;
    for (args, all) in [
        (vec!["doctor"], false),
        (vec!["doctor", "--all-sessions"], true),
    ] {
        let args = args.into_iter().map(str::to_owned).collect::<Vec<_>>();
        let CliCommand::Doctor(scope) = parse_cli_command(&args).expect("doctor command") else {
            panic!("expected doctor");
        };
        assert_eq!(matches!(scope, SessionScope::All), all);
    }
    assert!(parse_cli_command(&args(&["doctor", "--unknown"])).is_err());
}

#[test]
fn eval_report_command_requires_path() {
    assert!(matches!(
        parse_cli_command(&args(&["eval", "report", ".proteus/events.jsonl"])),
        Ok(CliCommand::EvalReport(".proteus/events.jsonl"))
    ));
    assert!(parse_cli_command(&args(&["eval"])).is_err());
    assert!(parse_cli_command(&args(&["eval", "report"])).is_err());
    assert!(parse_cli_command(&args(&["eval", "report", "path", "extra"])).is_err());
    assert!(parse_cli_command(&args(&["eval", "other", "path"])).is_err());
}

#[test]
fn prompt_replay_command_parses_options_strictly() {
    let exchange_id: ExchangeId = "7c25efa9-81b7-4412-863a-d90e46d2c894"
        .parse()
        .expect("exchange id");
    let id = exchange_id.to_string();
    for (task, expected) in [
        (
            args(&[
                "replay",
                "prompt",
                "/tmp/session/journal.jsonl",
                "--exchange-id",
                &id,
                "--allow-hosted-tools",
                "--json",
            ]),
            PromptReplayCommand {
                source: PathBuf::from("/tmp/session/journal.jsonl"),
                exchange_id: Some(exchange_id),
                allow_hosted_tools: true,
                json: true,
            },
        ),
        (
            args(&["replay", "prompt", "/tmp/session"]),
            PromptReplayCommand {
                source: PathBuf::from("/tmp/session"),
                exchange_id: None,
                allow_hosted_tools: false,
                json: false,
            },
        ),
    ] {
        let CliCommand::PromptReplay(command) = parse_cli_command(&task).expect("parse") else {
            panic!("expected prompt replay: {task:?}");
        };
        assert_eq!(command, expected);
    }
    for (tail, expected) in [
        (
            &["/tmp/session", "--exchange-id", "not-a-uuid"][..],
            "invalid --exchange-id 'not-a-uuid':",
        ),
        (
            &["/tmp/session", "--exchange-id", "--json"][..],
            "invalid --exchange-id '--json':",
        ),
        (
            &["/tmp/session", "extra"][..],
            "usage: proteus replay prompt ",
        ),
        (
            &["/tmp/session", "--exchange-id"][..],
            "usage: proteus replay prompt ",
        ),
        (
            &["/tmp/session", "--json", "--json"][..],
            "--json may be specified only once",
        ),
    ] {
        let task = args(&["replay", "prompt"])
            .into_iter()
            .chain(args(tail))
            .collect::<Vec<_>>();
        let error = parse_cli_command(&task)
            .err()
            .expect("must reject replay arguments");
        assert!(error.to_string().starts_with(expected), "{task:?}: {error}");
    }
}

#[test]
fn removed_workflow_replay_does_not_fall_through_to_inference() {
    for task in [&["replay"][..], &["replay", "workflow", "/tmp/session"][..]] {
        match parse_cli_command(&args(task)) {
            Err(error) => assert!(
                error
                    .to_string()
                    .starts_with("usage: proteus replay prompt ")
            ),
            Ok(_) => panic!("reserved replay command was accepted: {task:?}"),
        }
    }
    assert!(matches!(
        parse_cli_command(&args(&["replay", "prompt", "/tmp/session"])).unwrap(),
        CliCommand::PromptReplay(_)
    ));
}

#[test]
fn init_command_defaults_to_coding_profile_and_reserves_its_namespace() {
    for (task, expected) in [
        (&["init"][..], InitProfile::Coding),
        (&["init", "coding"][..], InitProfile::Coding),
        (&["init", "safe"][..], InitProfile::Safe),
        (&["init", "codex"][..], InitProfile::Codex),
        (&["init", "full"][..], InitProfile::Full),
    ] {
        assert!(matches!(
            parse_cli_command(&args(task)),
            Ok(CliCommand::Init(profile)) if profile == expected
        ));
    }
    assert!(parse_cli_command(&args(&["init", "bad"])).is_err());
    assert!(parse_cli_command(&args(&["init", "safe", "extra"])).is_err());
    assert!(matches!(
        parse_cli_command(&args(&["doctor"])).unwrap(),
        CliCommand::Doctor(crate::cli_doctor::SessionScope::Workspace)
    ));
}

#[test]
fn parent_session_flag_is_restricted_to_fresh_stdio_children() {
    let parent = proteus_contracts::domain::new_session_id().to_string();
    let cli = Cli::try_parse_from([
        "proteus",
        "--parent-session-id",
        &parent,
        "--new-session",
        "server",
        "stdio",
    ])
    .unwrap();
    assert_eq!(cli.parent_session_id.unwrap().to_string(), parent);
    validate_parent_session(&cli, &parse_cli_command(&cli.task).unwrap()).unwrap();
    for tail in [vec!["server", "http"], vec!["server", "acp"], vec!["task"]] {
        let mut args = vec!["proteus", "--parent-session-id", &parent, "--new-session"];
        args.extend(tail);
        let cli = Cli::try_parse_from(args).unwrap();
        assert!(validate_parent_session(&cli, &parse_cli_command(&cli.task).unwrap()).is_err());
    }
    assert!(
        Cli::try_parse_from(["proteus", "--parent-session-id", &parent, "server", "stdio"])
            .is_err()
    );
    assert!(
        Cli::try_parse_from([
            "proteus",
            "--parent-session-id",
            "invalid",
            "--new-session",
            "server",
            "stdio"
        ])
        .is_err()
    );
    assert!(
        Cli::try_parse_from([
            "proteus",
            "--parent-session-id",
            &parent,
            "--new-session",
            "--resume-session",
            "/tmp/session",
            "server",
            "stdio"
        ])
        .is_err()
    );
}
