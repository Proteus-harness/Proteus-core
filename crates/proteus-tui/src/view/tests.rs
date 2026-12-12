use super::*;
use crate::{
    picker::Picker,
    prompt::Prompt,
    state::{Opened, Panel},
};
use proteus_contracts::{
    app_protocol::{
        AppApprovalRequest, AppPendingRequests, AppServerEvent,
        config::{ConfigModel, ConfigSummary, ModelOption},
    },
    contracts::{UserInputQuestion, UserInputRequest},
    domain::{ToolCall, new_session_id},
};
use ratatui::{Terminal, backend::TestBackend};

fn ui() -> Ui {
    let mut ui = Ui::new(Opened {
        dir: "/test".into(),
        config: ConfigSummary {
            cwd: "/tmp/Проект".into(),
            model: Some(ConfigModel {
                provider: "local".into(),
                name: "demo".into(),
                label: "Модель".into(),
            }),
            model_options: vec![ModelOption {
                name: "demo".into(),
                label: "Модель".into(),
                provider: "local".into(),
                ..Default::default()
            }],
            permission_mode: "normal".into(),
            ..Default::default()
        },
    });
    ui.connected = true;
    ui
}

fn draw(ui: &mut Ui, width: u16, height: u16) -> String {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
    terminal.draw(|f| render(f, ui, 0)).unwrap();
    let backend = terminal.backend();
    if backend.cursor_visible() {
        let position = backend.cursor_position();
        assert!(position.x < width && position.y < height);
    }
    backend.to_string()
}

#[test]
fn layouts_reflow_across_tiny_mobile_and_wide_terminals() {
    let mut ui = ui();
    for (width, height) in [
        (1, 1),
        (21, 6),
        (22, 7),
        (34, 11),
        (70, 20),
        (128, 40),
        (200, 65),
    ] {
        ui.panel = None;
        ui.chat.rows.clear();
        let welcome = draw(&mut ui, width, height);
        if width >= 22 {
            assert!(welcome.contains("Новый чат"), "{welcome}");
        }
        ui.composer.draft.replace("猫\n🙂".repeat(20));
        ui.chat.user("Проверка\x1b[2J".into(), vec![]);
        let chat = draw(&mut ui, width, height);
        assert!(!chat.contains('\x1b'));
        if width >= 34 {
            assert!(chat.contains("Проверка�[2J"), "{chat}");
        }
        ui.panel = Some(Panel::Picker(Picker::models(&ui.config)));
        let picker = draw(&mut ui, width, height);
        if width >= 34 {
            assert!(picker.contains("Модель · 1"), "{picker}");
        }
    }
}

#[test]
fn a_pending_secret_never_appears_in_a_frame_or_the_saved_draft() {
    let mut ui = ui();
    ui.paste("keep this draft");
    let mut pending = AppPendingRequests::new(new_session_id(), "test".into());
    pending.user_inputs.push(UserInputRequest::new(
        "request",
        "/work".into(),
        vec![UserInputQuestion::new("q", "Ввод", "Ответ?", vec![]).with_secret(true)],
    ));
    ui.event(AppServerEvent::PendingRequestsUpdated {
        snapshot: Box::new(pending.clone()),
    });
    ui.paste("masked-value");
    for (w, h) in [(22, 7), (46, 18), (100, 34)] {
        let screen = draw(&mut ui, w, h);
        assert!(!screen.contains("masked") && !screen.contains("keep this draft"));
        assert!(screen.contains("••••"), "{screen}");
    }
    pending.user_inputs.clear();
    ui.event(AppServerEvent::PendingRequestsUpdated {
        snapshot: Box::new(pending),
    });
    assert_eq!(ui.composer.draft.text, "keep this draft");
}

#[test]
fn approval_arguments_are_readable_to_the_end_and_decision_is_always_visible() {
    let mut ui = ui();
    let request = AppApprovalRequest::new(
        "approval".into(),
        ToolCall::new(
            "call",
            "fixture",
            serde_json::json!({"field": "word ".repeat(250) + "END"}),
        ),
        "/workspace".into(),
        "test".into(),
        None,
    );
    ui.prompt = Some(Prompt::Approval {
        request: Box::new(request),
        allow: false,
    });
    let start = draw(&mut ui, 52, 14);
    assert!(start.contains("fixture") && start.contains("Отклонить") && !start.contains("END"));
    ui.panel_scroll = usize::MAX;
    let end = draw(&mut ui, 52, 14);
    assert!(
        end.contains("END") && end.contains("Разрешить один раз"),
        "{end}"
    );
}
