use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    fmt,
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
        // Declare before the lock so an evicted session is freed after it,
        // including if admission returns early.
        let _retired_session;
        let mut state = self.lock()?;
        _retired_session = state.ensure_session(session_id)?;
        let seq = state.next_seq;
        state.next_seq = state.next_seq.wrapping_add(1);
        let session = state
            .sessions
            .get_mut(&session_id)
            .expect("session inserted by ensure_session");
        if session.agents.contains_key(&path) {
            bail!("task_name '{task_name}' is already owned by this session");
        }
        session.prepare_spawn()?;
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
        // Formatting a result can allocate or run a component's Display
        // implementation. Only publication needs the collaboration lock.
        let (outcome, summary, error) = match result {
            Ok(result) => (
                terminal_result(&result),
                Some(retain_summary(result.summary, MAX_RETAINED_SUMMARY_BYTES)),
                None,
            ),
            Err(error) => (AgentOutcome::Error, None, Some(completion_error(&error))),
        };
        let (notify, retired_owner) = {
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
            record.outcome = Some(outcome);
            // The completion queue owns the one-shot presentation data. The
            // originating host owns a full AgentWorkflowContext/registry snapshot
            // and is needed only while the child is addressable.
            let retired_owner = record.owned_handle.take();
            record.interrupt_requested = false;
            let mut snapshot = view(path, record);
            snapshot.summary = summary;
            snapshot.error = error;
            let completion = QueuedCompletion {
                snapshot,
                history: record.history.clone(),
            };
            session.completions.push_back(completion);
            (session.notify.clone(), retired_owner)
        };
        drop(retired_owner);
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
        // Declare before the lock so an evicted session is freed after it,
        // including if admission returns early.
        let _retired_session;
        let mut state = self.lock()?;
        _retired_session = state.ensure_session(session_id)?;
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
    fn ensure_session(&mut self, session_id: SessionId) -> Result<Option<SessionState>> {
        if self.sessions.contains_key(&session_id) {
            return Ok(None);
        }
        // Each insertion can make room for only one new session, and all
        // insertions go through this cap.
        let retired = if self.sessions.len() >= MAX_SESSIONS {
            let id = self
                .sessions
                .iter()
                .filter(|(_, session)| session.all_terminal())
                .min_by_key(|(_, session)| session.seq)
                .map(|(id, _)| *id)
                .ok_or_else(|| anyhow!(
                    "collaboration session capacity reached ({MAX_SESSIONS}); active sessions are not evicted"
                ))?;
            self.sessions.remove(&id)
        } else {
            None
        };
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
        Ok(retired)
    }
}

impl SessionState {
    fn all_terminal(&self) -> bool {
        self.agents
            .values()
            .all(|record| record.outcome.is_some() && record.reserved_generation.is_none())
    }

    fn prepare_spawn(&mut self) -> Result<()> {
        if self.agents.len() < MAX_AGENTS_PER_SESSION {
            return self.ensure_completion_capacity();
        }
        let path = self
            .agents
            .iter()
            .filter(|(_, record)| {
                record.outcome.is_some() && record.reserved_generation.is_none()
            })
            .min_by_key(|(_, record)| record.seq)
            .map(|(path, _)| path)
            .ok_or_else(|| anyhow!(
                "collaboration agent capacity reached ({MAX_AGENTS_PER_SESSION}); active agents are not evicted"
            ))?;
        // Some terminal agents have already had their notifications drained.
        // Do not delete their resume address if that still leaves no room
        // to admit the new child.
        let removed = self
            .completions
            .iter()
            .filter(|queued| queued.snapshot.path == *path)
            .count();
        self.ensure_completion_capacity_for_queue(self.completions.len() - removed)?;
        let path = path.clone();
        self.agents.remove(&path);
        self.completions
            .retain(|queued| queued.snapshot.path != path);
        Ok(())
    }

    fn ensure_completion_capacity(&self) -> Result<()> {
        self.ensure_completion_capacity_for_queue(self.completions.len())
    }

    fn ensure_completion_capacity_for_queue(&self, queued: usize) -> Result<()> {
        let active = self
            .agents
            .values()
            .filter(|record| record.outcome.is_none() || record.reserved_generation.is_some())
            .count();
        if queued.saturating_add(active) >= MAX_OUTSTANDING_COMPLETIONS {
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

fn completion_error(error: &anyhow::Error) -> String {
    #[derive(Default)]
    struct Prefix {
        text: String,
        truncated: bool,
    }

    impl fmt::Write for Prefix {
        fn write_str(&mut self, fragment: &str) -> fmt::Result {
            if self.truncated {
                return Err(fmt::Error);
            }
            let remaining = MAX_RETAINED_ERROR_BYTES - self.text.len();
            let end = fragment.floor_char_boundary(remaining);
            self.truncated = end != fragment.len();
            let needed = self.text.len() + end;
            if needed > self.text.capacity() {
                let next = needed
                    .max(self.text.capacity() * 2)
                    .min(MAX_RETAINED_ERROR_BYTES);
                self.text.reserve_exact(next - self.text.len());
            }
            // If a scalar straddles the limit, later fragments may not fill
            // the unused bytes: the excerpt must stay an exact prefix.
            self.text.push_str(&fragment[..end]);
            if self.truncated {
                Err(fmt::Error)
            } else {
                Ok(())
            }
        }
    }

    let mut prefix = Prefix::default();
    let formatted = fmt::write(&mut prefix, format_args!("{error:#}"));
    if prefix.truncated {
        // The prefix is complete. Propagate the writer's stop signal through
        // Display so no formatter has to render discarded suffix fragments.
        prefix.text.shrink_to_fit();
    } else {
        formatted.expect("completion error formats");
    }
    prefix.text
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
    fn admitting_a_session_evicts_the_oldest_terminal_session_not_an_active_one() {
        let control = CollaborationControl::default();
        let active = crate::domain::new_session_id();
        control.reserve(active, "running", "role").unwrap();
        let terminal = crate::domain::new_session_id();
        let agent = control.reserve(terminal, "finished", "role").unwrap();
        control.complete(
            terminal,
            &agent.path,
            agent.generation,
            Ok(AgentControlResult::new(
                "completed child",
                AgentLifecycleStatus::Completed,
            )),
        );
        for _ in 2..MAX_SESSIONS {
            control
                .session_notify(crate::domain::new_session_id())
                .unwrap();
        }

        let incoming = crate::domain::new_session_id();
        control.reserve(incoming, "new", "role").unwrap();
        assert_eq!(control.list(active, None).unwrap().len(), 1);
        assert_eq!(control.list(incoming, None).unwrap().len(), 1);
        assert!(control.drain_completions(terminal).unwrap().is_empty());
        assert!(!control.lock().unwrap().sessions.contains_key(&terminal));
    }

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

    #[test]
    fn completion_stops_formatting_after_utf8_prefix_is_full() {
        use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

        #[derive(Debug)]
        struct FragmentedError(Arc<AtomicUsize>);
        impl fmt::Display for FragmentedError {
            fn fmt(&self, writer: &mut fmt::Formatter<'_>) -> fmt::Result {
                writer.write_str(&"x".repeat(MAX_RETAINED_ERROR_BYTES - 1))?;
                writer.write_str("🦀")?;
                self.0.fetch_add(1, Relaxed);
                writer.write_str("discarded")
            }
        }
        impl std::error::Error for FragmentedError {}

        let control = CollaborationControl::default();
        let session = crate::domain::new_session_id();
        let failed = control.reserve(session, "failure", "role").unwrap();
        let suffix_visits = Arc::new(AtomicUsize::new(0));
        control.complete(
            session,
            &failed.path,
            failed.generation,
            Err(anyhow::Error::new(FragmentedError(Arc::clone(
                &suffix_visits,
            )))),
        );
        let output = control.drain_completions(session).unwrap();
        assert_eq!(output.len(), 1);
        assert_eq!(
            output[0].error.as_deref(),
            Some("x".repeat(MAX_RETAINED_ERROR_BYTES - 1).as_str()),
        );
        assert_eq!(suffix_visits.load(Relaxed), 0);
    }

    fn filled_registry() -> (CollaborationControl, SessionId) {
        let control = CollaborationControl::default();
        let session = crate::domain::new_session_id();
        for i in 0..MAX_AGENTS_PER_SESSION {
            let agent = control
                .reserve(session, &format!("worker_{i}"), "role")
                .unwrap();
            control.complete(
                session,
                &agent.path,
                agent.generation,
                Ok(
                    AgentControlResult::new("done", AgentLifecycleStatus::Completed)
                        .with_child_thread_id(crate::domain::new_thread_id())
                        .with_metadata(serde_json::json!({ "resumable": true })),
                ),
            );
        }
        (control, session)
    }

    #[test]
    fn rejected_spawn_keeps_oldest_resumable_agent_if_pruning_cannot_free_a_slot() {
        let (control, session) = filled_registry();
        let old = control.list(session, Some("worker_0")).unwrap();
        assert!(old[0].child_thread_id.is_some());
        let drained = control.drain_completions(session).unwrap().len();
        assert_eq!(drained, MAX_COMPLETIONS_PER_WAIT);
        for i in drained..2 * drained {
            assert!(matches!(
                control
                    .begin_followup(session, &format!("worker_{i}"))
                    .unwrap(),
                FollowupRequest::Idle(_)
            ));
        }
        let rejection = control.reserve(session, "new", "role").err().unwrap();
        assert!(
            rejection
                .to_string()
                .contains("completion capacity reached")
        );
        let remaining = control.list(session, Some("worker_0")).unwrap();
        assert_eq!(
            remaining.len(),
            1,
            "refusing a new child must not delete the old resume address"
        );
        assert_eq!(remaining[0].child_thread_id, old[0].child_thread_id);

        assert_eq!(control.drain_completions(session).unwrap().len(), drained);
        control.reserve(session, "new", "role").unwrap();
        assert!(control.list(session, Some("worker_0")).unwrap().is_empty());
        assert_eq!(
            control.list(session, None).unwrap().len(),
            MAX_AGENTS_PER_SESSION
        );
    }

    #[test]
    fn full_queue_can_admit_spawn_if_evicted_agent_has_a_queued_completion() {
        let (control, session) = filled_registry();
        control.reserve(session, "new", "role").unwrap();
        assert!(control.list(session, Some("worker_0")).unwrap().is_empty());
        let drained = control.drain_completions(session).unwrap();
        assert_eq!(drained[0].task_name, "worker_1");
    }
}
