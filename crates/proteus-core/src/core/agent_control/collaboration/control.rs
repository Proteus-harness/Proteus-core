use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    sync::{Arc, Mutex, MutexGuard, OnceLock},
};

use super::super::{history::HistoryRetention, retain_summary};
use anyhow::{Result, anyhow, bail};
use serde_json::Value;
use tokio::sync::Notify;

use crate::{
    contracts::{
        AgentAddress, AgentControlHandle, AgentControlResult, AgentControlToolHost,
        AgentLifecycleStatus, AgentRecordSnapshot,
    },
    domain::{SessionId, ThreadId},
};

const MAX_SESSIONS: usize = 64;
const MAX_AGENTS_PER_SESSION: usize = 64;
const MAX_COMPLETIONS_PER_WAIT: usize = 8;
pub(super) const MAX_OUTSTANDING_COMPLETIONS: usize = 64;
const MAX_RETAINED_SUMMARY_BYTES: usize = 16_000;
const MAX_RETAINED_ERROR_BYTES: usize = 4_000;

#[derive(Clone, Default)]
pub(super) struct CollaborationControl {
    inner: Arc<Mutex<ControlState>>,
}

#[derive(Default)]
struct ControlState {
    sessions: HashMap<SessionId, SessionState>,
    next_seq: u64,
}

struct SessionState {
    seq: u64,
    notify: Arc<Notify>,
    agents: BTreeMap<AgentAddress, AgentRecord>,
    completions: VecDeque<QueuedCompletion>,
}

type OwnedHandle = (Arc<dyn AgentControlToolHost>, AgentControlHandle);

struct AgentRecord {
    seq: u64,
    role: String,
    owned_handle: Option<OwnedHandle>,
    interrupt_requested: bool,
    generation: u64,
    reserved_generation: Option<u64>,
    outcome: Option<AgentOutcome>,
    history: Option<HistoryRetention>,
}

struct QueuedCompletion {
    snapshot: AgentRecordSnapshot,
    history: Option<HistoryRetention>,
}

impl QueuedCompletion {
    fn into_snapshot(mut self) -> AgentRecordSnapshot {
        if self
            .history
            .as_ref()
            .is_some_and(|history| !history.is_retained())
        {
            self.snapshot.child_thread_id = None;
        }
        self.snapshot
    }
}

enum AgentOutcome {
    Result {
        status: AgentLifecycleStatus,
        child_thread_id: Option<ThreadId>,
    },
    Error,
}

pub(super) struct AgentReservation {
    pub path: AgentAddress,
    pub generation: u64,
}

/// Only this guard may roll back a launch before its monitor takes over.
pub(super) struct LaunchReservation {
    control: CollaborationControl,
    session: SessionId,
    path: AgentAddress,
    generation: Option<u64>,
    transferred: bool,
}

impl LaunchReservation {
    pub(super) fn transfer(&mut self) {
        self.transferred = true;
    }
}

impl Drop for LaunchReservation {
    fn drop(&mut self) {
        if self.transferred {
            return;
        }
        let Ok(mut state) = self.control.lock() else {
            return;
        };
        let Some(session) = state.sessions.get_mut(&self.session) else {
            return;
        };
        let Some(generation) = self.generation else {
            session.agents.remove(&self.path);
            return;
        };
        if let Some(record) = session.agents.get_mut(&self.path)
            && record.reserved_generation == Some(generation)
        {
            record.reserved_generation = None;
            record.interrupt_requested = false;
        }
    }
}

pub(super) struct RunningAgent {
    pub path: AgentAddress,
    pub owner: Arc<dyn AgentControlToolHost>,
    pub handle: AgentControlHandle,
}

pub(super) struct IdleFollowup {
    pub path: AgentAddress,
    pub role: String,
    pub task_id: String,
    pub generation: u64,
}

pub(super) enum FollowupRequest {
    Running(RunningAgent),
    Idle(IdleFollowup),
}

pub(super) struct InterruptRequest {
    pub path: AgentAddress,
    pub owned_handle: Option<OwnedHandle>,
    pub terminal: bool,
}

impl CollaborationControl {
    pub(super) fn shared() -> Self {
        static CONTROL: OnceLock<CollaborationControl> = OnceLock::new();
        CONTROL.get_or_init(Self::default).clone()
    }

    pub(super) fn reserve(
        &self,
        session_id: SessionId,
        task_name: &str,
        role: &str,
    ) -> Result<AgentReservation> {
        let path = AgentAddress::child(task_name)?;
        let mut state = self.lock()?;
        state.ensure_session(session_id)?;
        let seq = state.next_seq;
        state.next_seq = state.next_seq.wrapping_add(1);
        let session = state
            .sessions
            .get_mut(&session_id)
            .expect("session inserted by ensure_session");
        if session.agents.contains_key(&path) {
            bail!("task_name '{task_name}' is already owned by this session");
        }
        session.prune_for_spawn()?;
        session.ensure_completion_capacity()?;
        session.agents.insert(
            path.clone(),
            AgentRecord {
                seq,
                role: role.to_owned(),
                owned_handle: None,
                interrupt_requested: false,
                generation: 1,
                reserved_generation: None,
                outcome: None,
                history: None,
            },
        );
        Ok(AgentReservation {
            path,
            generation: 1,
        })
    }

    /// Bound by the runtime lifecycle notifier before the detached child runs.
    /// The shared token also expires completions that arrive after eviction.
    pub(super) fn bind_history(
        &self,
        session_id: SessionId,
        path: &AgentAddress,
        history: HistoryRetention,
    ) {
        if let Ok(mut state) = self.lock()
            && let Some(record) = state
                .sessions
                .get_mut(&session_id)
                .and_then(|session| session.agents.get_mut(path))
        {
            record.history = Some(history);
        }
    }

    pub(super) fn history_expired(
        &self,
        session_id: SessionId,
        path: &AgentAddress,
    ) -> Result<bool> {
        let state = self.lock()?;
        Ok(state
            .sessions
            .get(&session_id)
            .and_then(|session| session.agents.get(path))
            .and_then(|record| record.history.as_ref())
            .is_some_and(|history| !history.is_retained()))
    }

    pub(super) fn guard_launch(
        &self,
        session: SessionId,
        path: &AgentAddress,
        generation: Option<u64>,
    ) -> LaunchReservation {
        LaunchReservation {
            control: self.clone(),
            session,
            path: path.to_owned(),
            generation,
            transferred: false,
        }
    }

    pub(super) fn attach(
        &self,
        session_id: SessionId,
        path: &AgentAddress,
        generation: u64,
        handle: AgentControlHandle,
        owner: Arc<dyn AgentControlToolHost>,
    ) -> Result<bool> {
        let mut state = self.lock()?;
        let record = state
            .sessions
            .get_mut(&session_id)
            .and_then(|session| session.agents.get_mut(path))
            .ok_or_else(|| anyhow!("collaboration spawn reservation was lost"))?;
        if record.owned_handle.is_some() {
            bail!("collaboration agent handle is already attached");
        }
        if record.generation != generation || record.reserved_generation.is_some() {
            bail!("collaboration agent generation changed before attach");
        }
        record.owned_handle = Some((owner, handle));
        Ok(record.interrupt_requested)
    }

    pub(super) fn complete(
        &self,
        session_id: SessionId,
        path: &AgentAddress,
        generation: u64,
        result: Result<AgentControlResult>,
    ) {
        let notify = {
            let Ok(mut state) = self.lock() else {
                return;
            };
            let Some(session) = state.sessions.get_mut(&session_id) else {
                return;
            };
            let Some(record) = session.agents.get_mut(path) else {
                return;
            };
            if record.generation != generation || record.outcome.is_some() {
                return;
            }
            let (outcome, summary, error) = match result {
                Ok(result) => (
                    terminal_result(&result),
                    Some(retain_summary(result.summary, MAX_RETAINED_SUMMARY_BYTES)),
                    None,
                ),
                Err(error) => (
                    AgentOutcome::Error,
                    None,
                    Some(retain_summary(
                        format!("{error:#}"),
                        MAX_RETAINED_ERROR_BYTES,
                    )),
                ),
            };
            record.outcome = Some(outcome);
            // The completion queue owns the one-shot presentation data. The
            // originating host owns a full AgentWorkflowContext/registry snapshot
            // and is needed only while the child is addressable.
            record.owned_handle = None;
            record.interrupt_requested = false;
            let mut snapshot = view(path, record);
            snapshot.summary = summary;
            snapshot.error = error;
            let completion = QueuedCompletion {
                snapshot,
                history: record.history.clone(),
            };
            session.completions.push_back(completion);
            session.notify.clone()
        };
        notify.notify_waiters();
    }

    pub(super) fn list(
        &self,
        session_id: SessionId,
        path_prefix: Option<&str>,
    ) -> Result<Vec<AgentRecordSnapshot>> {
        let prefix = match path_prefix {
            None | Some("" | "/root" | "/root/") => None,
            Some(target) => Some(normalize_target(target)?),
        };
        let state = self.lock()?;
        let Some(session) = state.sessions.get(&session_id) else {
            return Ok(Vec::new());
        };
        if let Some(path) = prefix {
            return Ok(match session.agents.get(&path) {
                Some(record) => vec![view(&path, record)],
                None => Vec::new(),
            });
        }
        let mut records = session
            .agents
            .iter()
            .map(|(path, record)| (record.seq, view(path, record)))
            .collect::<Vec<_>>();
        records.sort_by_key(|(seq, _)| *seq);
        Ok(records.into_iter().map(|(_, view)| view).collect())
    }

    pub(super) fn drain_completions(
        &self,
        session_id: SessionId,
    ) -> Result<Vec<AgentRecordSnapshot>> {
        let mut state = self.lock()?;
        let Some(session) = state.sessions.get_mut(&session_id) else {
            return Ok(Vec::new());
        };
        let count = session.completions.len().min(MAX_COMPLETIONS_PER_WAIT);
        Ok(session
            .completions
            .drain(..count)
            .map(QueuedCompletion::into_snapshot)
            .collect())
    }

    pub(super) fn session_notify(&self, session_id: SessionId) -> Result<Arc<Notify>> {
        let mut state = self.lock()?;
        state.ensure_session(session_id)?;
        Ok(state
            .sessions
            .get(&session_id)
            .expect("session inserted by ensure_session")
            .notify
            .clone())
    }

    pub(super) fn running_agent(
        &self,
        session_id: SessionId,
        target: &str,
    ) -> Result<RunningAgent> {
        let path = normalize_target(target)?;
        let state = self.lock()?;
        let record = state
            .sessions
            .get(&session_id)
            .and_then(|session| session.agents.get(&path))
            .ok_or_else(|| anyhow!("unknown collaboration agent '{path}' in this session"))?;
        if record.outcome.is_some() && record.reserved_generation.is_none() {
            bail!("collaboration agent '{path}' is idle; use followup_task to start another turn");
        }
        let (owner, handle) = record
            .owned_handle
            .clone()
            .ok_or_else(|| anyhow!("collaboration agent '{path}' is still starting"))?;
        Ok(RunningAgent {
            path,
            owner,
            handle,
        })
    }

    pub(super) fn begin_followup(
        &self,
        session_id: SessionId,
        target: &str,
    ) -> Result<FollowupRequest> {
        let path = normalize_target(target)?;
        let mut state = self.lock()?;
        let session = state
            .sessions
            .get_mut(&session_id)
            .ok_or_else(|| anyhow!("unknown collaboration agent '{path}' in this session"))?;

        if let Some((owner, handle)) = session
            .agents
            .get(&path)
            .and_then(|record| record.owned_handle.clone())
        {
            return Ok(FollowupRequest::Running(RunningAgent {
                path,
                owner,
                handle,
            }));
        }
        session.ensure_completion_capacity()?;
        let record = session
            .agents
            .get_mut(&path)
            .ok_or_else(|| anyhow!("unknown collaboration agent '{path}' in this session"))?;
        if record.reserved_generation.is_some() {
            bail!("collaboration agent '{path}' already has a follow-up starting");
        }
        if record
            .history
            .as_ref()
            .is_some_and(|history| !history.is_retained())
        {
            bail!("collaboration agent '{path}' has no resumable task id");
        }
        let task_id = match &record.outcome {
            Some(AgentOutcome::Result {
                child_thread_id: Some(task_id),
                ..
            }) => task_id.clone(),
            Some(AgentOutcome::Result { .. }) => {
                bail!("collaboration agent '{path}' has no resumable task id")
            }
            Some(AgentOutcome::Error) => {
                bail!("collaboration agent '{path}' errored and cannot be resumed")
            }
            None => bail!("collaboration agent '{path}' is still starting"),
        };
        let generation = record.generation.wrapping_add(1);
        record.reserved_generation = Some(generation);
        Ok(FollowupRequest::Idle(IdleFollowup {
            path,
            role: record.role.clone(),
            task_id: task_id.to_string(),
            generation,
        }))
    }

    pub(super) fn attach_followup(
        &self,
        session_id: SessionId,
        followup: &IdleFollowup,
        handle: AgentControlHandle,
        owner: Arc<dyn AgentControlToolHost>,
    ) -> Result<bool> {
        let mut state = self.lock()?;
        let record = state
            .sessions
            .get_mut(&session_id)
            .and_then(|session| session.agents.get_mut(&followup.path))
            .ok_or_else(|| anyhow!("collaboration follow-up reservation was lost"))?;
        if record.reserved_generation != Some(followup.generation)
            || record.owned_handle.is_some()
            || record.outcome.is_none()
        {
            bail!("collaboration follow-up generation changed before attach");
        }
        let interrupt_requested = record.interrupt_requested;
        record.generation = followup.generation;
        record.reserved_generation = None;
        record.owned_handle = Some((owner, handle));
        record.outcome = None;
        record.interrupt_requested = false;
        Ok(interrupt_requested)
    }

    pub(super) fn request_interrupt(
        &self,
        session_id: SessionId,
        target: &str,
    ) -> Result<InterruptRequest> {
        let path = normalize_target(target)?;
        let mut state = self.lock()?;
        let record = state
            .sessions
            .get_mut(&session_id)
            .and_then(|session| session.agents.get_mut(&path))
            .ok_or_else(|| anyhow!("unknown collaboration agent '{path}' in this session"))?;
        let terminal = record.outcome.is_some() && record.reserved_generation.is_none();
        if !terminal {
            record.interrupt_requested = true;
        }
        Ok(InterruptRequest {
            path,
            owned_handle: record.owned_handle.clone(),
            terminal,
        })
    }

    fn lock(&self) -> Result<MutexGuard<'_, ControlState>> {
        self.inner
            .lock()
            .map_err(|_| anyhow!("collaboration control lock poisoned"))
    }
}

impl ControlState {
    fn ensure_session(&mut self, session_id: SessionId) -> Result<()> {
        if self.sessions.contains_key(&session_id) {
            return Ok(());
        }
        while self.sessions.len() >= MAX_SESSIONS {
            let evict = self
                .sessions
                .iter()
                .filter(|(_, session)| session.all_terminal())
                .min_by_key(|(_, session)| session.seq)
                .map(|(id, _)| *id);
            match evict {
                Some(id) => {
                    self.sessions.remove(&id);
                }
                None => bail!(
                    "collaboration session capacity reached ({MAX_SESSIONS}); active sessions are not evicted"
                ),
            }
        }
        let seq = self.next_seq;
        self.next_seq = self.next_seq.wrapping_add(1);
        self.sessions.insert(
            session_id,
            SessionState {
                seq,
                notify: Arc::new(Notify::new()),
                agents: BTreeMap::new(),
                completions: VecDeque::new(),
            },
        );
        Ok(())
    }
}

impl SessionState {
    fn all_terminal(&self) -> bool {
        self.agents
            .values()
            .all(|record| record.outcome.is_some() && record.reserved_generation.is_none())
    }

    fn prune_for_spawn(&mut self) -> Result<()> {
        while self.agents.len() >= MAX_AGENTS_PER_SESSION {
            let evict = self
                .agents
                .iter()
                .filter(|(_, record)| {
                    record.outcome.is_some() && record.reserved_generation.is_none()
                })
                .min_by_key(|(_, record)| record.seq)
                .map(|(path, _)| path.clone());
            match evict {
                Some(path) => {
                    self.agents.remove(&path);
                    self.completions
                        .retain(|queued| queued.snapshot.path != path);
                }
                None => bail!(
                    "collaboration agent capacity reached ({MAX_AGENTS_PER_SESSION}); active agents are not evicted"
                ),
            }
        }
        Ok(())
    }

    fn ensure_completion_capacity(&self) -> Result<()> {
        let active = self
            .agents
            .values()
            .filter(|record| record.outcome.is_none() || record.reserved_generation.is_some())
            .count();
        if self.completions.len().saturating_add(active) >= MAX_OUTSTANDING_COMPLETIONS {
            bail!(
                "collaboration completion capacity reached ({MAX_OUTSTANDING_COMPLETIONS}); drain updates with wait_agent before starting more work"
            );
        }
        Ok(())
    }
}

fn view(path: &AgentAddress, record: &AgentRecord) -> AgentRecordSnapshot {
    let (status, child_thread_id) = match &record.outcome {
        _ if record.reserved_generation.is_some() => (AgentLifecycleStatus::Starting, None),
        Some(AgentOutcome::Result {
            status,
            child_thread_id,
        }) => (*status, *child_thread_id),
        Some(AgentOutcome::Error) => (AgentLifecycleStatus::Errored, None),
        None if record.owned_handle.is_some() => (AgentLifecycleStatus::Running, None),
        None => (AgentLifecycleStatus::Starting, None),
    };
    let child_thread_id = if record
        .history
        .as_ref()
        .is_some_and(|history| !history.is_retained())
    {
        None
    } else {
        child_thread_id
    };
    AgentRecordSnapshot {
        path: path.clone(),
        task_name: child_name(path).into(),
        agent_type: record.role.clone(),
        generation: record.reserved_generation.unwrap_or(record.generation),
        status,
        child_thread_id,
        summary: None,
        error: None,
    }
}

fn terminal_result(result: &AgentControlResult) -> AgentOutcome {
    let child_thread_id = result
        .metadata
        .get("resumable")
        .and_then(Value::as_bool)
        .filter(|resumable| *resumable)
        .and(result.child_thread_id);
    AgentOutcome::Result {
        status: result.status,
        child_thread_id,
    }
}

// SessionState::agents is populated only by reserve, using AgentAddress::child.
pub(super) fn child_name(path: &AgentAddress) -> &str {
    path.task_name().expect("only child agents are registered")
}

fn normalize_target(target: &str) -> Result<AgentAddress> {
    match target {
        "/root" => bail!("collaboration target must be a child address"),
        path if path.starts_with('/') => AgentAddress::parse(path),
        name => AgentAddress::child(name),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_summaries_and_errors_are_owned_only_by_the_completion_queue() {
        let control = CollaborationControl::default();
        let session = crate::domain::new_session_id();
        let summary = "я".repeat(1 << 20);
        for i in 0..8 {
            let agent = control
                .reserve(session, &format!("agent_{i}"), "role")
                .unwrap();
            control.complete(
                session,
                &agent.path,
                agent.generation,
                Ok(AgentControlResult::new(
                    summary.clone(),
                    AgentLifecycleStatus::Completed,
                )),
            );
        }
        let failed = control.reserve(session, "failure", "role").unwrap();
        control.complete(
            session,
            &failed.path,
            failed.generation,
            Err(anyhow!("{summary}")),
        );

        let results = control.drain_completions(session).unwrap();
        assert_eq!(results.len(), 8);
        for result in &results {
            let text = result.summary.as_ref().unwrap();
            assert_eq!(text, &summary[..MAX_RETAINED_SUMMARY_BYTES]);
            assert_eq!(text.capacity(), MAX_RETAINED_SUMMARY_BYTES);
        }
        let errors = control.drain_completions(session).unwrap();
        let error = errors[0].error.as_ref().unwrap();
        assert_eq!(error, &summary[..MAX_RETAINED_ERROR_BYTES]);
        assert_eq!(error.capacity(), MAX_RETAINED_ERROR_BYTES);
        assert!(control.drain_completions(session).unwrap().is_empty());
        assert!(
            control
                .list(session, None)
                .unwrap()
                .iter()
                .all(|row| { row.summary.is_none() && row.error.is_none() })
        );
    }
}
