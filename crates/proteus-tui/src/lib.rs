//! Full-screen terminal client of the public Proteus HTTP/SSE app-server.
//! The UI is a synchronous state machine. Only the edge of this crate owns
//! a terminal, a child process and concurrent IO.
mod backend;
mod commands;
mod picker;
mod prompt;
mod queue;
mod state;
mod text;
mod tool;
mod transcript;
mod transport;
mod view;

use std::{
    io::{self, Stdout},
    process::Command,
    time::Duration,
};

use anyhow::{Context, Result, bail};
use crossterm::{
    cursor::Show,
    event::{
        DisableBracketedPaste, EnableBracketedPaste, Event, EventStream, KeyCode, KeyEventKind,
        KeyModifiers,
    },
    execute,
    style::ResetColor,
    terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode},
};
use futures_util::StreamExt;
use proteus_contracts::app_protocol::AppServerEvent;
use ratatui::{Terminal, backend::CrosstermBackend};
use state::{Reply, Ticket, Ui};
use tokio::{
    sync::mpsc,
    task::JoinSet,
    time::{Instant, MissedTickBehavior, interval, sleep},
};

use crate::{backend::Server, transport::Client};

type Screen = Terminal<CrosstermBackend<Stdout>>;
type Feed = mpsc::Receiver<Result<Box<AppServerEvent>>>;

struct Restore;

impl Drop for Restore {
    fn drop(&mut self) {
        let _ = execute!(
            io::stdout(),
            DisableBracketedPaste,
            ResetColor,
            Show,
            LeaveAlternateScreen
        );
        let _ = disable_raw_mode();
    }
}

#[cfg(unix)]
async fn interrupted() -> Result<()> {
    use tokio::signal::unix::{SignalKind, signal};
    let mut term = signal(SignalKind::terminate())?;
    let mut hup = signal(SignalKind::hangup())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut quit = signal(SignalKind::quit())?;
    tokio::select! {
        _ = term.recv() => {}
        _ = hup.recv() => {}
        _ = interrupt.recv() => {}
        _ = quit.recv() => {}
    }
    Ok(())
}

#[cfg(not(unix))]
async fn interrupted() -> Result<()> {
    Ok(tokio::signal::ctrl_c().await?)
}

/// The command must launch a managed Core HTTP child speaking the pipe
/// handshake. Session and permission choices belong to the calling CLI.
pub async fn run(command: Command) -> Result<()> {
    enable_raw_mode().context("включение терминального режима")?;
    let restore = Restore;
    execute!(io::stdout(), EnterAlternateScreen, EnableBracketedPaste)?;
    let mut screen = Terminal::new(CrosstermBackend::new(io::stdout()))?;
    let mut inputs = EventStream::new();
    let interrupt = interrupted();
    tokio::pin!(interrupt);
    let ready = async {
        let server = Server::launch(command).await?;
        let opened = server.api.bootstrap().await?;
        Ok::<_, anyhow::Error>((server, opened))
    };
    tokio::pin!(ready);
    screen.draw(view::connecting)?;
    let (mut server, opened) = loop {
        tokio::select! {
            result = &mut interrupt => return result,
            result = &mut ready => break result?,
            input = inputs.next() => match input.context("терминал закрыт")?? {
                Event::Key(key) if key.code == KeyCode::Esc
                    || (key.modifiers.contains(KeyModifiers::CONTROL)
                        && matches!(key.code, KeyCode::Char('c' | 'q'))) => return Ok(()),
                Event::Resize(_, _) => { screen.draw(view::connecting)?; }
                _ => {}
            }
        }
    };
    let result = tokio::select! {
        result = &mut interrupt => result,
        result = interact(&mut screen, &mut inputs, &mut server, Ui::new(opened)) => result,
    };
    drop(inputs);
    drop(screen);
    drop(restore);
    let shutdown = server.shutdown().await;
    result?;
    shutdown
}

fn subscribe(client: Client, ui: &Ui) -> Feed {
    let dir = ui.dir.clone();
    let (tx, rx) = mpsc::channel(64);
    tokio::spawn(async move {
        loop {
            let result = tokio::select! {
                _ = tx.closed() => break,
                result = client.events(&dir, &tx) => result,
            };
            let Err(error) = result else { break };
            if tx.send(Err(error)).await.is_err() {
                break;
            }
            sleep(Duration::from_millis(800)).await;
        }
    });
    rx
}

async fn interact(
    screen: &mut Screen,
    inputs: &mut EventStream,
    server: &mut Server,
    mut ui: Ui,
) -> Result<()> {
    let mut feed = subscribe(server.api.clone(), &ui);
    let mut jobs: JoinSet<(Ticket, Result<Reply, String>)> = JoinSet::new();
    let mut clock = interval(Duration::from_millis(33));
    clock.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let start = Instant::now();
    let mut dirty = true;
    let mut frame = 0;
    while !ui.quit {
        tokio::select! {
            status = server.child.wait() => bail!("Core неожиданно завершился ({})", status?),
            _ = clock.tick(), if dirty || ui.busy.is_some() || ui.active() => {
                let tick = (start.elapsed().as_millis() / 132) as usize;
                if dirty || tick != frame {
                    frame = tick;
                    screen.draw(|f| view::render(f, &mut ui, tick))?;
                    dirty = false;
                }
                continue;
            }
            update = feed.recv() => match update.context("подписка Core закрыта")? {
                Ok(event) => {
                    let pending = matches!(*event, AppServerEvent::PendingRequestsUpdated { .. });
                    ui.event(*event);
                    // Present a new decision surface before reading more keys.
                    if pending {
                        screen.draw(|f| view::render(f, &mut ui, frame))?;
                        dirty = false;
                        continue;
                    }
                }
                Err(error) => ui.disconnected(format!("Переподключение · {error:#}")),
            },
            Some(done) = jobs.join_next(), if !jobs.is_empty() => {
                let (ticket, result) = done?;
                if ui.finish(ticket, result) {
                    jobs = JoinSet::new();
                    feed = subscribe(server.api.clone(), &ui);
                }
            }
            input = inputs.next() => match input.context("терминал закрыт")?? {
                Event::Key(key) if key.kind != KeyEventKind::Release => {
                    if let Some(action) = ui.key(key) {
                        let ticket = ui.begin(&action);
                        let api = server.api.clone();
                        let dir = ui.dir.clone();
                        jobs.spawn(async move {
                            (ticket, api.execute(&dir, action).await.map_err(|e| format!("{e:#}")))
                        });
                    }
                }
                Event::Paste(text) => ui.paste(&text),
                Event::Resize(_, _) => {}
                _ => continue,
            }
        }
        dirty = true;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
