//! Bounded resident-process pool and resumable-task index for the process
//! subagent runner.
//!
//! One mutex owner keeps idle/reserved/leased state and `task_id` bindings
//! coherent. Resume preparation removes its child from the eviction set before
//! the detached execution waits for a role permit, so a concurrent fresh turn
//! cannot clear and reuse that process in between prepare and lease.

use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, anyhow, bail};

use super::super::history::HistoryRetention;
use super::{child::ChildProcess, config::ProcessRoleConfig};
use crate::domain::SessionId;

pub(super) struct ProcessPool {
    idle: Vec<IdleChild>,
    reserved: HashMap<u64, ReservedChild>,
    leased: HashSet<u64>,
    resumable: HashMap<String, ResumableProcessTask>,
    next_process_id: u64,
    clock: u64,
    max_idle_processes: usize,
}

pub(super) struct PooledChild {
    pub child: ChildProcess,
    pub cwd: PathBuf,
    pub id: u64,
    pub role: String,
    pub parent_session_id: SessionId,
    pub used: bool,
}

struct IdleChild {
    child: PooledChild,
    last_used: u64,
}

struct ReservedChild {
    child: PooledChild,
    task_id: String,
}

#[derive(Debug, Clone)]
struct ResumableProcessTask {
    session_id: SessionId,
    role: String,
    process_id: u64,
    cwd: PathBuf,
    history: HistoryRetention,
}

#[derive(Debug, Clone)]
pub(super) struct ResumeReservation {
    process_id: u64,
    task_id: String,
    pub history: HistoryRetention,
}

pub(super) struct ReleaseOutcome {
    pub retained: bool,
    pub evicted: Vec<PooledChild>,
}

impl ProcessPool {
    pub(super) fn new(max_idle_processes: usize) -> Self {
        Self {
            idle: Vec::new(),
            reserved: HashMap::new(),
            leased: HashSet::new(),
            resumable: HashMap::new(),
            next_process_id: 0,
            clock: 0,
            max_idle_processes,
        }
    }

    /// Atomically validates and removes a resume target from the idle
    /// eviction set. The child remains reserved until execution acquires its
    /// role permit or the pending launch is cancelled/rolled back.
    pub(super) fn reserve_resume(
        &mut self,
        task_id: &str,
        session_id: SessionId,
        role: &str,
        cwd: &Path,
    ) -> Result<ResumeReservation> {
        let requested_cwd = canonical_cwd(cwd);
        let task = self
            .resumable
            .get(task_id)
            .cloned()
            .ok_or_else(unknown_task_id)?;
        if task.session_id != session_id {
            bail!("unknown task_id (expired or from another session)");
        }
        if task.role != role {
            bail!(
                "task_id belongs to agent profile {}, but request profile is {role}",
                task.role
            );
        }
        if task.cwd != requested_cwd {
            bail!("task_id belongs to a different workspace");
        }

        if let Some(index) = self
            .idle
            .iter()
            .position(|entry| entry.child.id == task.process_id)
        {
            let mut entry = self.idle.swap_remove(index).child;
            if !entry.child.is_alive() {
                self.purge_process(task.process_id);
                bail!("unknown task_id (subagent child process exited)");
            }
            self.reserved.insert(
                task.process_id,
                ReservedChild {
                    child: entry,
                    task_id: task_id.to_owned(),
                },
            );
            return Ok(ResumeReservation {
                process_id: task.process_id,
                task_id: task_id.to_owned(),
                history: task.history,
            });
        }
        if self.reserved.contains_key(&task.process_id) {
            bail!("task_id belongs to a subagent resume that is still starting");
        }
        if self.leased.contains(&task.process_id) {
            bail!("task_id belongs to a subagent that is still running; wait for it first");
        }

        self.purge_process(task.process_id);
        bail!("unknown task_id (subagent child process was restarted)")
    }

    pub(super) fn lease_reserved(
        &mut self,
        reservation: &ResumeReservation,
    ) -> Result<PooledChild> {
        let reserved = self
            .reserved
            .remove(&reservation.process_id)
            .ok_or_else(|| anyhow!("subagent resume reservation was lost"))?;
        if reserved.task_id != reservation.task_id {
            self.purge_process(reservation.process_id);
            bail!("subagent resume reservation changed before lease");
        }
        let mut child = reserved.child;
        if !child.child.is_alive() {
            self.purge_process(child.id);
            bail!("unknown task_id (subagent child process exited)");
        }
        self.leased.insert(child.id);
        Ok(child)
    }

    /// Rolls back a prepared resume that never reached a child turn. The
    /// previous task binding survives only if the child remains inside the
    /// bounded idle set.
    pub(super) fn cancel_reservation(
        &mut self,
        reservation: &ResumeReservation,
    ) -> Result<ReleaseOutcome> {
        let reserved = self
            .reserved
            .remove(&reservation.process_id)
            .ok_or_else(|| anyhow!("subagent resume reservation was lost"))?;
        if reserved.task_id != reservation.task_id {
            self.purge_process(reservation.process_id);
            bail!("subagent resume reservation changed before rollback");
        }
        let mut evicted = Vec::new();
        self.push_idle(reserved.child, &mut evicted);
        Ok(ReleaseOutcome {
            retained: self.resumable.contains_key(&reservation.task_id),
            evicted,
        })
    }

    /// Reuses the least recently used same-parent/same-role/same-cwd idle
    /// process for a fresh task. Reserved and leased children are never considered.
    pub(super) fn lease_fresh(
        &mut self,
        binary: &Path,
        role_name: &str,
        role: &ProcessRoleConfig,
        cwd: &Path,
        parent_session_id: SessionId,
        child_depth_budget: u64,
    ) -> Result<PooledChild> {
        let cwd_key = canonical_cwd(cwd);
        let mut oldest: Option<(usize, u64)> = None;
        let mut index = 0;
        while index < self.idle.len() {
            let entry = &mut self.idle[index];
            if !entry.child.child.is_alive() {
                let dead = self.idle.swap_remove(index).child;
                self.purge_process(dead.id);
                continue;
            }
            if entry.child.parent_session_id == parent_session_id
                && entry.child.role == role_name
                && entry.child.cwd == cwd_key
                && oldest.is_none_or(|(_, last_used)| entry.last_used < last_used)
            {
                // Removing a later dead entry only swaps in the unvisited tail.
                oldest = Some((index, entry.last_used));
            }
            index += 1;
        }
        if let Some((index, _)) = oldest {
            let child = self.idle.swap_remove(index).child;
            // Fresh leasing forfeits the previous history before NewSession
            // or a concurrent follow-up can observe its old resume binding.
            self.purge_process(child.id);
            self.leased.insert(child.id);
            return Ok(child);
        }

        let id = self.next_process_id;
        self.next_process_id = self.next_process_id.wrapping_add(1);
        let child = ChildProcess::spawn(
            binary,
            &role.config,
            &role.args,
            cwd,
            parent_session_id,
            child_depth_budget,
        )
        .with_context(|| format!("failed to spawn process agent profile {role_name}"))?;
        self.leased.insert(id);
        Ok(PooledChild {
            id,
            child,
            cwd: cwd_key,
            role: role_name.to_owned(),
            parent_session_id,
            used: false,
        })
    }

    /// Returns a terminal child to the bounded idle pool and installs exactly
    /// one resumable task binding for its current history. The returned flag is
    /// authoritative: cap pressure may immediately evict this same child.
    pub(super) fn release(
        &mut self,
        child: PooledChild,
        alive: bool,
        session_id: SessionId,
        task_id: String,
        history: HistoryRetention,
    ) -> ReleaseOutcome {
        self.leased.remove(&child.id);
        // A resumed turn keeps the same live history across generations.
        if self
            .resumable
            .get(&task_id)
            .is_some_and(|task| task.history.same_history(&history))
        {
            self.resumable.remove(&task_id);
        }
        self.purge_process(child.id);
        if !alive {
            history.expire();
            return ReleaseOutcome {
                retained: false,
                evicted: vec![child],
            };
        }

        let process_id = child.id;
        self.resumable.insert(
            task_id.clone(),
            ResumableProcessTask {
                session_id,
                role: child.role.clone(),
                process_id,
                cwd: child.cwd.clone(),
                history,
            },
        );
        let mut evicted = Vec::new();
        self.push_idle(child, &mut evicted);
        ReleaseOutcome {
            retained: self.resumable.contains_key(&task_id),
            evicted,
        }
    }

    pub(super) fn discard(&mut self, child: PooledChild) {
        self.leased.remove(&child.id);
        self.purge_process(child.id);
    }

    fn push_idle(&mut self, mut child: PooledChild, evicted: &mut Vec<PooledChild>) {
        // A peer may have exited while reserved, or after its turn completed
        // but before taking the pool lock. Do not advertise it as resumable.
        if self.max_idle_processes == 0 || !child.child.is_alive() {
            self.purge_process(child.id);
            evicted.push(child);
            return;
        }
        if self.idle.len() >= self.max_idle_processes {
            // Reclaim unusable peers before applying LRU to live history.
            // Avoid probing every idle peer while there is spare capacity.
            let first_removed = evicted.len();
            evicted.extend(
                self.idle
                    .extract_if(.., |entry| !entry.child.child.is_alive())
                    .map(|entry| entry.child),
            );
            let dead = &evicted[first_removed..];
            match dead {
                [] => {}
                [dead] => self.purge_process(dead.id),
                // Several idle peers can exit together (for example after
                // sleep). Expire their bindings in one walk under the pool lock.
                dead => {
                    let ids: HashSet<_> = dead.iter().map(|child| child.id).collect();
                    self.purge_matching(|id| ids.contains(&id));
                }
            }
        }
        self.clock = self.clock.saturating_add(1);
        self.idle.push(IdleChild {
            child,
            last_used: self.clock,
        });
        while self.idle.len() > self.max_idle_processes {
            let Some(index) = self
                .idle
                .iter()
                .enumerate()
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(index, _)| index)
            else {
                break;
            };
            let victim = self.idle.swap_remove(index).child;
            self.purge_process(victim.id);
            evicted.push(victim);
        }
    }

    fn purge_process(&mut self, process_id: u64) {
        self.purge_matching(|id| id == process_id);
    }

    fn purge_matching(&mut self, matches: impl Fn(u64) -> bool) {
        self.resumable.retain(|_, task| {
            if matches(task.process_id) {
                task.history.expire();
                false
            } else {
                true
            }
        });
    }
}

impl Drop for ProcessPool {
    fn drop(&mut self) {
        for task in self.resumable.values() {
            task.history.expire();
        }
    }
}

fn canonical_cwd(cwd: &Path) -> PathBuf {
    std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf())
}

fn unknown_task_id() -> anyhow::Error {
    anyhow!("unknown task_id (expired or from another session)")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(id: u64, session_id: SessionId, cwd: &Path) -> PooledChild {
        PooledChild {
            id,
            child: ChildProcess::test_fixture(),
            cwd: cwd.to_path_buf(),
            parent_session_id: session_id,
            role: "helper".to_owned(),
            used: true,
        }
    }

    #[tokio::test]
    async fn full_idle_pool_reclaims_exited_peer_before_evicting_live_history() {
        let directory = tempfile::tempdir().unwrap();
        let cwd = directory.path().canonicalize().unwrap();
        let session_id = crate::domain::new_session_id();
        let mut pool = ProcessPool::new(2);
        let retained = HistoryRetention::new();
        let exited = HistoryRetention::new();
        for (id, task, history) in [(1, "first", &retained), (2, "second", &exited)] {
            let outcome = pool.release(
                fixture(id, session_id, &cwd),
                true,
                session_id,
                task.into(),
                history.clone(),
            );
            assert!(outcome.retained);
            assert!(outcome.evicted.is_empty());
        }
        pool.idle[1].child.child.kill().await;
        let newest = HistoryRetention::new();
        let outcome = pool.release(
            fixture(3, session_id, &cwd),
            true,
            session_id,
            "third".into(),
            newest.clone(),
        );

        assert_eq!(
            outcome
                .evicted
                .iter()
                .map(|child| child.id)
                .collect::<Vec<_>>(),
            vec![2],
            "the exited newer peer cannot displace the live LRU peer"
        );
        assert!(outcome.retained && newest.is_retained());
        assert!(retained.is_retained());
        assert!(!exited.is_retained());
        let reservation = pool
            .reserve_resume("first", session_id, "helper", &cwd)
            .unwrap();
        assert_eq!(reservation.process_id, 1);
    }

    #[tokio::test]
    async fn a_burst_of_dead_idle_peers_preserves_the_live_resume_binding() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().canonicalize().unwrap();
        let session = crate::domain::new_session_id();
        let mut pool = ProcessPool::new(8);
        let old: Vec<_> = (0..8).map(|_| HistoryRetention::new()).collect();
        for (i, history) in old.iter().enumerate() {
            assert!(
                pool.release(
                    fixture(i as u64, session, &cwd),
                    true,
                    session,
                    i.to_string(),
                    history.clone()
                )
                .retained
            );
        }
        for entry in &mut pool.idle[1..] {
            entry.child.child.kill().await;
        }
        let new = HistoryRetention::new();
        let outcome = pool.release(
            fixture(8, session, &cwd),
            true,
            session,
            "new".into(),
            new.clone(),
        );
        assert_eq!(outcome.evicted.len(), 7);
        assert!(outcome.retained && new.is_retained() && old[0].is_retained());
        assert!(old[1..].iter().all(|history| !history.is_retained()));
        assert_eq!(pool.resumable.len(), 2);
        assert!(pool.reserve_resume("0", session, "helper", &cwd).is_ok());
    }

    #[tokio::test]
    async fn rollback_does_not_retain_an_exited_reserved_peer() {
        let directory = tempfile::tempdir().unwrap();
        let cwd = directory.path().canonicalize().unwrap();
        let session_id = crate::domain::new_session_id();
        let mut pool = ProcessPool::new(1);
        let stale = HistoryRetention::new();
        assert!(
            pool.release(
                fixture(1, session_id, &cwd),
                true,
                session_id,
                "stale".into(),
                stale.clone()
            )
            .retained
        );
        let reservation = pool
            .reserve_resume("stale", session_id, "helper", &cwd)
            .unwrap();
        pool.reserved.get_mut(&1).unwrap().child.child.kill().await;

        let healthy = HistoryRetention::new();
        assert!(
            pool.release(
                fixture(2, session_id, &cwd),
                true,
                session_id,
                "healthy".into(),
                healthy.clone()
            )
            .retained
        );
        let outcome = pool.cancel_reservation(&reservation).unwrap();

        assert!(
            !outcome.retained,
            "rollback cannot advertise a child that exited while reserved"
        );
        assert_eq!(
            outcome
                .evicted
                .iter()
                .map(|child| child.id)
                .collect::<Vec<_>>(),
            vec![1]
        );
        assert!(!stale.is_retained());
        assert!(healthy.is_retained());
        assert!(
            pool.reserve_resume("healthy", session_id, "helper", &cwd)
                .is_ok()
        );
    }
}
