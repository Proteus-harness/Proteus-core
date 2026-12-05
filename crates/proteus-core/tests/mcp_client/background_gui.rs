use super::*;

#[tokio::test]
async fn bridge_uses_only_the_configured_session_and_returns_bounded_images() {
    check_bridge(false).await;
}

#[tokio::test]
async fn bridge_discovers_without_a_session_and_uses_only_its_dedicated_state_home() {
    check_bridge(true).await;
}

async fn check_bridge(dedicated: bool) {
    let dir = tempfile::tempdir().unwrap();
    let helper = dir.path().join("bgui.py");
    std::fs::write(
        &helper,
        r#"import json, os, sys
from pathlib import Path
command, session, *args = sys.argv[1:]
assert session == 'private-fixture'
assert os.environ.get('XDG_STATE_HOME') == os.environ.get('EXPECTED_STATE_HOME')
if command == 'screenshot':
    png = b'\x89PNG\r\n\x1a\n'
    if '--window' in args:
        png += b'x' * (1024 * 1024)
    Path(args[args.index('--path') + 1]).write_bytes(png)
    print(json.dumps({'width': 640, 'height': 480, 'coordinate_space': 'screen'}))
elif command == 'type':
    print(json.dumps(args))
else:
    print('no-op fixture')
"#,
    )
    .unwrap();
    let bridge = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/mcp/background_gui.py");
    let mut config = AppConfig::default();
    config.tools.enabled.clear();
    config.agent_control.surface = proteus_core::core::AgentControlSurface::None;
    let mut args = vec!["-B".into(), bridge, "--helper".into(), helper];
    let mut env = json!({"TMPDIR": dir.path()});
    if dedicated {
        let state_home = dir.path().join("proteus-only");
        env["EXPECTED_STATE_HOME"] = json!(state_home);
        env["XDG_STATE_HOME"] = json!(dir.path().join("must-be-overridden"));
        args.extend(["--state-home".into(), state_home]);
    } else {
        env["PROTEUS_BACKGROUND_GUI_SESSION"] = json!("private-fixture");
    }
    config.tools.mcp_servers.push(
        serde_json::from_value(json!({
            "name": "background_gui", "command": "python3",
            "args": args, "env": env,
            "timeout_ms": 2000, "max_response_bytes": 2097152,
        }))
        .unwrap(),
    );
    let registry = ModuleCatalog::from_config(&config)
        .unwrap()
        .build_tools_for_inspection(&config, dir.path())
        .unwrap();
    let invoke = |name, args| {
        let name = format!("background_gui__{name}");
        let tool = registry.get(&name).expect("background-gui tool discovered");
        let ctx = context(CancellationToken::new(), dir.path());
        async move {
            tool.invoke(&ToolCall::new(new_call_id(), name, args), ctx)
                .await
                .unwrap()
        }
    };

    let scoped = |mut args: Value| {
        if dedicated {
            args["session"] = json!("private-fixture");
        }
        args
    };
    let result = invoke("screenshot", scoped(json!({}))).await;
    assert!(result.ok);
    assert_eq!(result.output, "640x480 (screen pixels)");
    assert_eq!(
        result.content,
        [ToolContent::Image {
            mime_type: "image/png".into(),
            data: "iVBORw0KGgo=".into(),
        }]
    );
    let invalid_session = if dedicated {
        (json!({"session":"../../unsafe"}), "Invalid private")
    } else {
        (json!({"session":"another-session"}), "unexpected")
    };
    for (args, reason) in [
        invalid_session,
        (scoped(json!({"window":1})), "exceeds 1 MiB"),
    ] {
        let result = invoke("screenshot", args).await;
        assert!(!result.ok);
        assert!(result.text_or_status().contains(reason));
        assert!(result.content.is_empty());
    }
    if dedicated {
        let result = invoke("windows", json!({})).await;
        assert!(!result.ok);
        assert!(result.text_or_status().contains("Missing"));
    }
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);

    let result = invoke("type_text", scoped(json!({"text":"--literal"}))).await;
    assert!(result.ok);
    let argv: Value = serde_json::from_str(&result.output).unwrap();
    assert_eq!(argv, json!(["--", "--literal"]));
}
