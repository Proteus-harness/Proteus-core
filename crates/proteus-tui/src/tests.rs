use super::*;
use crate::{prompt::Prompt, state::Opened};
use crossterm::event::KeyEvent;
use proteus_contracts::{
    app_protocol::{
        AppApprovalRequest, AppPendingRequests, AppQueuedUserMessage, AppSessionSnapshot,
        StdioOutput, config::ConfigSummary,
    },
    contracts::{UserInputQuestion, UserInputRequest},
    domain::{ToolCall, new_message_id, new_session_id},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
    time::timeout,
};

fn ui() -> Ui {
    Ui::new(Opened {
        dir: "/tmp/ui project".into(),
        config: ConfigSummary::default(),
    })
}

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}
fn ctrl(ch: char) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(ch), KeyModifiers::CONTROL)
}

#[tokio::test]
async fn an_interrupted_stream_resubscribes_without_replaying_a_turn_or_draft() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let api = Client::new(listener.local_addr().unwrap(), "fixture".into());
    let mut ui = ui();
    let mut feed = subscribe(api, &ui);
    let id = new_message_id();
    let server = tokio::spawn(async move {
        let session_id = new_session_id();
        for retained in [false, true] {
            let (socket, _) = listener.accept().await.unwrap();
            let mut reader = BufReader::new(socket);
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            assert_eq!(
                line,
                "GET /events?session_dir=%2Ftmp%2Fui%20project HTTP/1.1\r\n"
            );
            while !line.trim().is_empty() {
                line.clear();
                reader.read_line(&mut line).await.unwrap();
            }
            let mut item = AppQueuedUserMessage::new(id, "коррекция");
            item.retained = retained;
            let pending = AppPendingRequests::new(session_id, "test".into())
                .with_queued_user_messages(vec![item]);
            let snapshot = AppSessionSnapshot {
                session_id,
                stream_id: "test".into(),
                seq: 0,
                root_thread_id: None,
                transcript: vec![],
                history: None,
                execution: Default::default(),
            };
            let mut socket = reader.into_inner();
            socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n").await.unwrap();
            for event in [
                AppServerEvent::PendingRequestsUpdated {
                    snapshot: Box::new(pending),
                },
                AppServerEvent::SessionSnapshot {
                    snapshot: Box::new(snapshot),
                },
                AppServerEvent::UserMessageSubmitted {
                    text: "one".into(),
                    images: vec![],
                },
            ] {
                let wire = serde_json::to_string(&StdioOutput::Event {
                    event: Box::new(event),
                })
                .unwrap();
                socket
                    .write_all(format!("event: output\ndata: {wire}\n\n").as_bytes())
                    .await
                    .unwrap();
            }
        }
    });
    timeout(Duration::from_secs(5), async {
        for _ in 0..3 {
            ui.event(*feed.recv().await.unwrap().unwrap());
        }
        assert!(!ui.queued[0].retained);
        let error = feed.recv().await.unwrap().unwrap_err();
        ui.disconnected(error.to_string());
        ui.paste("сохранить");
        assert!(ui.key(ctrl('s')).is_none());
        assert!(ui.key(key(KeyCode::Enter)).is_none());
        for _ in 0..3 {
            ui.event(*feed.recv().await.unwrap().unwrap());
        }
        server.await.unwrap();
    })
    .await
    .expect("reconnect");
    assert!(ui.connected);
    assert_eq!(ui.composer.draft.text, "сохранить");
    assert_eq!(ui.chat.rows.len(), 1);
    assert_eq!(ui.queued.len(), 1);
    assert!(ui.queued[0].retained);
    assert_eq!(ui.queued[0].message_id, id);
}

#[test]
fn lost_connection_preserves_hidden_question_focus_and_resets_approval_selection() {
    let mut ui = ui();
    ui.connected = true;
    let mut pending = AppPendingRequests::new(new_session_id(), "test".into());
    pending.user_inputs.push(UserInputRequest::new(
        "question",
        "/".into(),
        vec![UserInputQuestion::new("q", "", "", vec![]).with_secret(true)],
    ));
    ui.event(AppServerEvent::PendingRequestsUpdated {
        snapshot: Box::new(pending.clone()),
    });
    ui.paste("private");
    ui.disconnected("offline".into());
    ui.paste("more");
    assert!(ui.composer.draft.text.is_empty());
    assert!(ui.key(key(KeyCode::Enter)).is_none());
    ui.event(AppServerEvent::PendingRequestsUpdated {
        snapshot: Box::new(pending.clone()),
    });
    assert!(
        matches!(ui.prompt.as_ref(), Some(Prompt::Input(form)) if form.current().unwrap().1.custom.text.starts_with("private"))
    );
    pending.user_inputs.clear();
    pending.approvals.push(AppApprovalRequest::new(
        "id".into(),
        ToolCall::new("call", "probe", serde_json::json!({})),
        "/".into(),
        "ask".into(),
        None,
    ));
    ui.connected = true;
    ui.event(AppServerEvent::PendingRequestsUpdated {
        snapshot: Box::new(pending),
    });
    ui.key(key(KeyCode::Right));
    ui.disconnected("offline".into());
    assert!(matches!(
        ui.prompt,
        Some(Prompt::Approval { allow: false, .. })
    ));
}

#[test]
fn commands_are_distinct_from_literal_messages_and_repeat_does_not_submit() {
    let mut ui = ui();
    ui.connected = true;
    ui.paste("//literal");
    let mut repeat = key(KeyCode::Enter);
    repeat.kind = KeyEventKind::Repeat;
    assert!(ui.key(repeat).is_none());
    assert!(
        matches!(ui.key(key(KeyCode::Enter)), Some(state::Action::Submit { text, command: false, .. }) if text == "/literal")
    );
    ui.paste("/profile arg");
    assert!(
        matches!(ui.key(key(KeyCode::Enter)), Some(state::Action::Submit { text, command: true, .. }) if text == "/profile arg")
    );
    ui.paste("next");
    ui.key(key(KeyCode::Up));
    assert_eq!(ui.composer.draft.text, "/profile arg");
    ui.key(key(KeyCode::Down));
    assert_eq!(ui.composer.draft.text, "next");
}

#[test]
fn final_output_is_available_even_when_a_workflow_does_not_append_an_assistant_row() {
    use proteus_contracts::domain::AgentOutput;
    let mut ui = ui();
    ui.connected = true;
    ui.chat.user("ping".into(), vec![]);
    let mut rows = std::mem::take(&mut ui.chat.rows);
    let mut reply = rows[0].clone();
    reply.role = "assistant".into();
    reply.text = "pong".into();
    for appended in [false, true] {
        ui.panel = None;
        ui.event(AppServerEvent::TurnOutput {
            output: Box::new(AgentOutput::text("pong")),
        });
        if appended {
            rows.push(reply.clone());
        }
        ui.event(AppServerEvent::SessionSnapshot {
            snapshot: Box::new(AppSessionSnapshot {
                session_id: new_session_id(),
                stream_id: "test".into(),
                seq: 4,
                root_thread_id: None,
                transcript: rows.clone(),
                history: None,
                execution: Default::default(),
            }),
        });
        assert_eq!(ui.panel.is_some(), !appended);
    }
}

fn command(name: &str) -> proteus_contracts::app_protocol::commands::UserCommand {
    use proteus_contracts::app_protocol::commands::{CommandKind, UserCommand};
    UserCommand {
        name: name.into(),
        description: "Команда сервера".into(),
        arguments: "[TEXT]".into(),
        kind: CommandKind::Prompt,
        source: "profile".into(),
    }
}

#[test]
fn a_late_catalog_cannot_replace_an_editor_or_retire_a_pending_turn() {
    use state::Action;
    let mut ui = ui();
    ui.connected = true;
    let read = ui.key(key(KeyCode::Char('/'))).unwrap();
    let ticket = ui.begin(&read);
    assert!(ui.loading_commands && ui.busy.is_none());
    ui.key(key(KeyCode::Esc));
    ui.paste("hello text");
    let send = ui.key(key(KeyCode::Enter)).unwrap();
    ui.begin(&send);
    assert!(matches!(send, Action::Submit { command: true, .. }));
    ui.paste("следующий текст");
    ui.finish(ticket, Ok(Reply::Commands(vec![command("hello")])));
    assert!(ui.panel.is_none() && ui.suggestions.is_none() && ui.active());
    assert_eq!(ui.composer.draft.text, "следующий текст");
    assert!(matches!(ui.key(ctrl('c')), Some(Action::Cancel(_))));
}

#[test]
fn a_palette_never_sends_the_selected_server_command_even_with_draft_arguments() {
    use state::Panel;
    let mut ui = ui();
    ui.connected = true;
    for (draft, expected) in [
        ("первый\nвторой", "/hello первый\nвторой"),
        ("/other те же", "/hello те же"),
        ("//abc", "/hello //abc"),
    ] {
        ui.composer.draft.replace(draft.into());
        let open = if draft.starts_with('/') {
            key(KeyCode::Tab)
        } else {
            ctrl('p')
        };
        let read = ui.key(open).unwrap();
        let ticket = ui.begin(&read);
        ui.paste("hlo");
        ui.finish(ticket, Ok(Reply::Commands(vec![command("hello")])));
        assert!(matches!(&ui.panel, Some(Panel::Picker(p)) if p.visible.len() == 1));
        assert!(ui.key(key(KeyCode::Enter)).is_none());
        assert_eq!(ui.composer.draft.text, expected);
    }
}

#[test]
fn slash_selection_survives_a_late_command_and_paste_never_autocompletes() {
    let mut ui = ui();
    ui.connected = true;
    let read = ui.key(key(KeyCode::Char('/'))).unwrap();
    let ticket = ui.begin(&read);
    ui.key(key(KeyCode::Char('s')));
    ui.key(key(KeyCode::Down));
    let chosen = ui
        .suggestions
        .as_ref()
        .unwrap()
        .current()
        .unwrap()
        .title
        .clone();
    ui.finish(ticket, Ok(Reply::Commands(vec![command("s")])));
    assert_eq!(
        ui.suggestions.as_ref().unwrap().current().unwrap().title,
        chosen
    );
    ui.key(ctrl('c'));
    ui.paste("//hello\n/new");
    assert!(ui.suggestions.is_none());
    assert!(
        matches!(ui.key(key(KeyCode::Enter)), Some(state::Action::Submit { text, command: false, .. }) if text == "/hello\n/new")
    );
}

#[test]
fn reasoning_is_an_opaque_session_choice_and_is_missing_without_a_select() {
    use state::{Action, Catalog, Panel};
    let mut ui = ui();
    ui.connected = true;
    ui.config.reasoning.effort_options = vec!["never-infer".into()];
    let read = ui.key(ctrl('r')).unwrap();
    let ticket = ui.begin(&read);
    ui.finish(
        ticket,
        Ok(Reply::Catalog(Catalog::Effort, ui.config.clone())),
    );
    assert!(ui.panel.is_none());
    ui.config.session_settings.push(
        serde_json::from_value(serde_json::json!({
            "id": "reasoning_effort", "name": "Reasoning", "category": null,
            "control": {"type":"select", "value":"first-server-token", "options":[
                {"name":"L", "value":"first-server-token", "description":null},
                {"name":"H", "value":"opaque/future3", "description":null}
            ]}
        }))
        .unwrap(),
    );
    let ticket = ui.begin(&read);
    ui.finish(
        ticket,
        Ok(Reply::Catalog(Catalog::Effort, ui.config.clone())),
    );
    assert!(matches!(&ui.panel, Some(Panel::Picker(p)) if p.current().unwrap().current));
    ui.key(key(KeyCode::Down));
    assert!(
        matches!(ui.key(key(KeyCode::Enter)), Some(Action::Setting(s))
        if s.id == "reasoning_effort" && s.value == "opaque/future3")
    );
}
