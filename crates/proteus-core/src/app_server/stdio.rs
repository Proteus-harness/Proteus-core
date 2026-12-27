use std::{path::PathBuf, sync::Arc};

use anyhow::Result;
use serde::{Serialize, Serializer};
use serde_json::Value;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt},
    sync::mpsc,
};

use crate::{contracts::CancellationToken, core::AppConfig};

use super::{AppServerEvent, StdioOutput, StdioRequest, WireEvent, to_payload};
use super::{queued_messages::queued_response, runs::SendDispatch};

mod session;

const STDIO_RETAINED_LINE_LIMIT: usize = 4 * 1024;

// A session subscriber already owns immutable event data. Keep that owner
// through the bounded queue instead of copying it into an owned wire envelope.
pub(super) enum WriterOutput {
    Owned(StdioOutput),
    SharedEvent(Arc<AppServerEvent>),
}

impl Serialize for WriterOutput {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        match self {
            Self::Owned(output) => output.serialize(serializer),
            Self::SharedEvent(event) => WireEvent::Event { event }.serialize(serializer),
        }
    }
}

// The input can remain idle (or mid-line) indefinitely after commands finish.
async fn read_line_reaping<T: 'static>(
    reader: &mut (impl tokio::io::AsyncBufRead + Unpin),
    line: &mut String,
    commands: &mut tokio::task::JoinSet<T>,
) -> std::io::Result<usize> {
    if commands.is_empty() {
        return reader.read_line(line).await;
    }
    let read = reader.read_line(line);
    tokio::pin!(read);
    loop {
        // read_line is not cancellation-safe: keep the same future when a
        // command completes so partially received UTF-8 bytes stay intact.
        tokio::select! {
            biased;
            result = &mut read => return result,
            _ = commands.join_next(), if !commands.is_empty() => {}
        }
    }
}

#[cfg(test)]
mod read_line_tests {
    use super::*;
    use std::time::Duration;
    use tokio::{io::BufReader, sync::oneshot};

    #[tokio::test]
    async fn reaps_completed_commands_while_preserving_a_partial_utf8_line() {
        struct OnDrop(Option<oneshot::Sender<()>>);
        impl Drop for OnDrop {
            fn drop(&mut self) {
                let _ = self.0.take().unwrap().send(());
            }
        }

        let (mut input, output) = tokio::io::duplex(64);
        let mut reader = BufReader::new(output);
        let mut line = String::new();
        let mut commands = tokio::task::JoinSet::new();
        let (finish, started) = oneshot::channel();
        let (release, dropped) = oneshot::channel();
        commands.spawn(async move {
            started.await.unwrap();
            OnDrop(Some(release))
        });
        input.write_all(b"{\"body\":\"\xd0").await.unwrap();
        let complete_line = async {
            // Use an explicit poll below to ensure the reader accepted the
            // prefix before allowing the command to return.
            finish.send(()).unwrap();
            tokio::time::timeout(Duration::from_secs(1), dropped)
                .await
                .expect("completed command stayed retained while stdin waited")
                .unwrap();
            input.write_all(b"\xb0\"}\n").await.unwrap();
        };
        let (size, ()) = {
            let read = read_line_reaping(&mut reader, &mut line, &mut commands);
            tokio::pin!(read);
            std::future::poll_fn(|cx| {
                assert!(std::future::Future::poll(read.as_mut(), cx).is_pending());
                std::task::Poll::Ready(())
            })
            .await;
            tokio::join!(read, complete_line)
        };
        assert_eq!(line, "{\"body\":\"а\"}\n");
        assert_eq!(size.unwrap(), line.len());
        assert!(commands.is_empty());
    }
}

pub async fn run_stdio_app_server(
    config: AppConfig,
    cwd: PathBuf,
    config_path: Option<PathBuf>,
    resume_session_dir: Option<PathBuf>,
    fresh_session: bool,
    parent_session_id: Option<crate::domain::SessionId>,
) -> Result<()> {
    let original_config = Arc::new(config);
    let original_cwd = cwd.clone();
    let (output_tx, output_rx) = mpsc::channel::<WriterOutput>(256);
    let child = parent_session_id.map(|parent| super::StdioChild {
        parent,
        peer_output: (std::env::var_os(crate::core::PROCESS_PEER_EVENTS_ENV).as_deref()
            == Some(std::ffi::OsStr::new("1")))
        .then_some(&output_tx),
    });
    let mut server = if child.is_some() {
        anyhow::ensure!(
            fresh_session && resume_session_dir.is_none(),
            "parent session requires a fresh stdio session"
        );
        super::AgentAppServer::launch_fresh(
            original_config.clone(),
            cwd,
            config_path.as_deref(),
            child.as_ref(),
        )
        .await?
    } else {
        super::startup::launch_selected(
            original_config.clone(),
            cwd,
            config_path.as_deref(),
            resume_session_dir,
            fresh_session,
        )
        .await?
    };
    let (mut bridge, _) = session::start_bridge(&server, &output_tx).await?;

    let writer = tokio::spawn(write_stdio(output_rx));

    let mut stdin = tokio::io::BufReader::new(tokio::io::stdin());
    let mut line = String::new();
    let mut shutdown_requested = false;
    // Command/tool preparation happens before RunRegistry admission. Count the
    // entire request so rotation cannot retire its runtime midway.
    let mut commands = tokio::task::JoinSet::new();

    let read_result = loop {
        match read_line_reaping(&mut stdin, &mut line, &mut commands).await {
            Ok(0) => break Ok(()),
            Ok(_) => {}
            Err(error) => break Err(error),
        }
        while commands.try_join_next().is_some() {}
        let request = parse_stdio_line(&line);
        if line.capacity() > STDIO_RETAINED_LINE_LIMIT {
            line = String::new();
        } else {
            line.clear();
        }
        let Some(request) = request else {
            continue;
        };

        let request = match request {
            Ok(request) => request,
            Err(error) => {
                send_stdio_response(
                    &output_tx,
                    None,
                    Err(anyhow::anyhow!("invalid JSONL request: {error}")),
                )
                .await;
                continue;
            }
        };
        let id = request.id();

        match request {
            StdioRequest::NewSession { .. } => {
                if !commands.is_empty() {
                    send_stdio_response(
                        &output_tx,
                        id,
                        Err(anyhow::anyhow!(
                            "new session requires an idle command stream"
                        )),
                    )
                    .await;
                    continue;
                }
                if let Err(error) = server.close_idle_runs().await {
                    send_stdio_response(&output_tx, id, Err(error)).await;
                    continue;
                }
                // Do not publish the retired runtime's Shutdown to the next
                // logical task. Release it before launching replacement modules.
                session::stop_bridge(bridge).await;
                server.events.detach_process_peer();
                server.shutdown().await;
                drop(server);
                let replacement = async {
                    let next = super::AgentAppServer::launch_fresh(
                        original_config.clone(),
                        original_cwd.clone(),
                        config_path.as_deref(),
                        child.as_ref(),
                    )
                    .await?;
                    let (bridge, identity) = session::start_bridge(&next, &output_tx).await?;
                    Ok::<_, anyhow::Error>((next, bridge, identity))
                }
                .await;
                match replacement {
                    Ok((next, next_bridge, identity)) => {
                        server = next;
                        bridge = next_bridge;
                        send_stdio_response(
                            &output_tx,
                            id,
                            Ok(Some(serde_json::to_value(identity)?)),
                        )
                        .await;
                    }
                    Err(error) => {
                        // The old session is closed. No half-open connection is
                        // usable after a failed rotation.
                        send_stdio_response(
                            &output_tx,
                            id,
                            Err(anyhow::anyhow!("new session failed: {error:#}")),
                        )
                        .await;
                        drop(output_tx);
                        writer.await??;
                        return Err(error);
                    }
                }
            }
            StdioRequest::ExecuteCommand { .. } | StdioRequest::Remember { .. } => {
                let server = server.clone();
                let tx = output_tx.clone();
                commands.spawn(async move {
                    let result = server.dispatch_command(request).await;
                    send_stdio_response(&tx, id, result).await;
                });
            }
            StdioRequest::Send {
                id,
                text,
                images,
                options,
            } => {
                match server
                    .dispatch_user_message(
                        id.clone(),
                        crate::domain::UserMessageInput { text, images },
                        options,
                        CancellationToken::new(),
                    )
                    .await
                {
                    Ok(SendDispatch::Queued(receipt)) => {
                        send_stdio_response(
                            &output_tx,
                            id,
                            Ok(Some(queued_response(&receipt, None))),
                        )
                        .await;
                    }
                    Ok(SendDispatch::Started(result)) => {
                        let tx = output_tx.clone();
                        let pooled_child = child.is_some().then(|| server.clone());
                        tokio::spawn(async move {
                            let result = match result.await {
                                Ok(result) => result.and_then(encode_turn_output),
                                Err(error) => Err(error.into()),
                            };
                            send_stdio_response(&tx, id, result).await;
                            // A settled turn can be reported before reclaiming workers.
                            // The session admission lock arbitrates an immediate follow-up.
                            if let Some(child) = pooled_child
                                && let Err(error) = child.release_idle_component_workers().await
                            {
                                eprintln!(
                                    "warning: could not release idle component workers: {error:#}"
                                );
                            }
                        });
                    }
                    Err(error) => send_stdio_response(&output_tx, id, Err(error)).await,
                }
            }
            // A process peer asks for the effective permission mode before Send.
            // Remote catalog discovery here would make even a local permission
            // check depend on provider availability. Public clients retain All.
            StdioRequest::ConfigSummary { .. }
                if child.as_ref().is_some_and(|c| c.peer_output.is_some()) =>
            {
                send_stdio_response(
                    &output_tx,
                    id,
                    Ok(Some(server.local_config_summary().await)),
                )
                .await;
            }
            StdioRequest::SetPermissionMode { mode, .. } => {
                let result = server
                    .set_permission_mode(mode)
                    .await
                    .map(|()| Some(serde_json::json!({ "mode": mode })));
                send_stdio_response(&output_tx, id, result).await;
            }
            StdioRequest::SetModelConfiguration {
                model,
                reasoning,
                stream,
                ..
            } => {
                let result = if commands.is_empty() {
                    server
                        .apply_model_configuration(model, reasoning, stream)
                        .await
                } else {
                    Err(anyhow::anyhow!(
                        "model configuration requires an idle command stream"
                    ))
                };
                send_stdio_response(&output_tx, id, result.map(|_| None)).await;
            }
            StdioRequest::ReloadTools { .. } => {
                let result = server.reload_tools().await.and_then(to_payload);
                send_stdio_response(&output_tx, id, result).await;
            }
            StdioRequest::Shutdown { .. } => {
                shutdown_requested = true;
                server.shutdown().await;
                send_stdio_response(&output_tx, id, Ok(None)).await;
                break Ok(());
            }
            command => {
                let result = server.dispatch_command(command).await;
                send_stdio_response(&output_tx, id, result).await;
            }
        }
    };

    // A failed local input transport still owns an admitted runtime and its
    // outstanding requests. Shut down and drain just as for a clean EOF.
    if !shutdown_requested {
        server.shutdown().await;
    }
    // Keep EOF semantics: service requests admitted before disconnect finish
    // normally; session-owned commands and tools already settled in shutdown.
    while commands.join_next().await.is_some() {}
    if let Some(bridge) = bridge {
        let _ = bridge.await;
    }
    drop(output_tx);
    let writer_result = writer.await;
    // A broken output can accompany a read failure. Keep the original error
    // while still joining the writer and releasing its output queue.
    read_result?;
    writer_result??;
    Ok(())
}

const STDIO_OWNED_WRITE_BYTES: usize = 256 * 1024;

async fn write_owned_stdio_line(line: Vec<u8>) -> Result<()> {
    tokio::task::spawn_blocking(move || {
        use std::io::Write;
        let mut stdout = std::io::stdout().lock();
        stdout.write_all(&line)?;
        stdout.flush()
    })
    .await??;
    Ok(())
}

async fn write_stdio(mut output_rx: mpsc::Receiver<WriterOutput>) -> Result<()> {
    let mut stdout = tokio::io::BufWriter::new(tokio::io::stdout());
    let mut line = Vec::new();
    while let Some(output) = output_rx.recv().await {
        line.reserve(128);
        serde_json::to_writer(&mut line, &output)?;
        // Do not retain the original snapshot while stdout is blocked.
        drop(output);
        // Large frames bypass BufWriter; include the terminator in
        // that write rather than scheduling a second stdout operation.
        line.reserve_exact(1);
        line.push(b'\n');
        if line.len() >= STDIO_OWNED_WRITE_BYTES {
            // Each previous iteration already flushed. Move this whole
            // encoded row into a blocking write rather than retaining it
            // alongside Tokio Stdout's private copy while the pipe drains.
            write_owned_stdio_line(std::mem::take(&mut line)).await?;
        } else {
            stdout.write_all(&line).await?;
            stdout.flush().await?;
        }
        if line.capacity() > STDIO_RETAINED_LINE_LIMIT {
            line = Vec::new();
        } else {
            line.clear();
        }
    }
    Ok(())
}

/// The reply channel already owns the completed turn's text. For a large
/// capacity-tight body, move it into the canonical payload's text field rather
/// than retaining both the result and a second String during serialization.
fn encode_turn_output(mut output: crate::domain::AgentOutput) -> Result<Option<Value>> {
    const MIN_BODY_BYTES: usize = 64 * 1024;
    if output.text.len() < MIN_BODY_BYTES || output.text.len() != output.text.capacity() {
        return to_payload(output);
    }

    let text = std::mem::take(&mut output.text);
    let mut json = serde_json::to_value(&output)?;
    if let Some(Value::String(slot)) = json.get_mut("text")
        && slot.is_empty()
    {
        *slot = text;
        return Ok(Some(json));
    }
    // If the schema changes, preserve the ordinary typed serializer.
    output.text = text;
    drop(json);
    to_payload(output)
}

#[cfg(test)]
#[test]
fn finished_turn_payload_preserves_text_owner_and_exact_jsonl_shape() {
    for (len, spare) in [(13, 0), (65_535, 0), (65_536, 0), (65_537, 256 * 1024)] {
        let mut text = String::with_capacity(len + spare);
        text.push_str("🦀\n\"");
        text.extend(std::iter::repeat_n('x', len - text.len()));
        let address = text.as_ptr();
        let output = crate::domain::AgentOutput::new(
            text,
            serde_json::json!({"z":{"nested":[null,"ю\r",-0.0]},"a":[1,true]}),
        );
        let expected = to_payload(&output).unwrap();
        let encoded = encode_turn_output(output).unwrap();
        let frame =
            |data| WriterOutput::Owned(super::command_response(Some("done".into()), Ok(data)));
        assert_eq!(
            serde_json::to_vec(&frame(encoded.clone())).unwrap(),
            serde_json::to_vec(&frame(expected)).unwrap()
        );
        let Value::String(selected) = &encoded.as_ref().unwrap()["text"] else {
            panic!("text changed shape");
        };
        assert_eq!(selected.capacity(), len);
        if len >= 65_536 && spare == 0 {
            assert_eq!(selected.as_ptr(), address);
        }
    }
}

fn parse_stdio_line(line: &str) -> Option<serde_json::Result<StdioRequest>> {
    // Match Tokio Lines: strip CR only immediately before a terminal LF.
    let line = if let Some(line) = line.strip_suffix('\n') {
        line.strip_suffix('\r').unwrap_or(line)
    } else {
        line
    };
    (!line.trim().is_empty()).then(|| serde_json::from_str(line))
}

async fn send_stdio_response(
    output_tx: &mpsc::Sender<WriterOutput>,
    id: Option<String>,
    result: Result<Option<Value>>,
) {
    let _ = output_tx
        .send(WriterOutput::Owned(super::command_response(id, result)))
        .await;
}
