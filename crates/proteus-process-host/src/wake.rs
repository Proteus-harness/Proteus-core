//! Coalesced notifications shared by transport workers and a protocol owner.
use std::{
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

/// Capture a revision before examining queues, then wait for it to change.
/// Notifications between examining a queue and waiting cannot be lost.
#[derive(Clone, Debug, Default)]
pub struct ProcessWake {
    inner: Arc<Signal>,
}

#[derive(Debug, Default)]
struct Signal {
    revision: AtomicU64,
    // The notifier and waiter still rendezvous under the same mutex so
    // checking the predicate and enrolling in the Condvar cannot race.
    waiting: Mutex<()>,
    changed: Condvar,
}

impl ProcessWake {
    pub fn revision(&self) -> u64 {
        self.inner.revision.load(Ordering::Acquire)
    }

    pub fn notify(&self) {
        let _waiting = self
            .inner
            .waiting
            .lock()
            .expect("process wake lock poisoned");
        self.inner.revision.fetch_add(1, Ordering::Release);
        self.inner.changed.notify_all();
    }

    pub fn wait(&self, observed: u64, timeout: Option<Duration>) {
        let waiting = self
            .inner
            .waiting
            .lock()
            .expect("process wake lock poisoned");
        match timeout {
            Some(timeout) => {
                let _guard = self
                    .inner
                    .changed
                    .wait_timeout_while(waiting, timeout, |_| self.revision() == observed)
                    .expect("process wake lock poisoned while waiting");
            }
            None => {
                let _guard = self
                    .inner
                    .changed
                    .wait_while(waiting, |_| self.revision() == observed)
                    .expect("process wake lock poisoned while waiting");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queue_observation_does_not_wait_on_condition_mutex() {
        let wake = ProcessWake::default();
        wake.notify();
        let bookkeeping = wake.inner.waiting.lock().unwrap();
        let observed = wake.clone();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (result_tx, result_rx) = std::sync::mpsc::channel();
        let reader = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            result_tx.send(observed.revision()).unwrap();
        });
        started_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        let result = result_rx.recv_timeout(Duration::from_secs(2));
        drop(bookkeeping);
        reader.join().unwrap();
        eprintln!("queue revision while the wait lock is held: {result:?}");
        assert_eq!(
            result,
            Ok(1),
            "queue observation blocked behind the condition mutex"
        );
    }

    #[test]
    fn one_update_releases_multiple_waiters_to_the_same_revision() {
        let wake = ProcessWake::default();
        let observed = wake.revision();
        let ready = std::sync::Barrier::new(5);
        let (updates_tx, updates_rx) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            for _ in 0..4 {
                let wake = &wake;
                let ready = &ready;
                let updates_tx = updates_tx.clone();
                scope.spawn(move || {
                    ready.wait();
                    wake.wait(observed, Some(Duration::from_secs(5)));
                    updates_tx.send(wake.revision()).unwrap();
                });
            }
            ready.wait();
            wake.notify();
            for _ in 0..4 {
                assert_eq!(
                    updates_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
                    observed.wrapping_add(1)
                );
            }
        });
    }

    #[test]
    fn notification_before_wait_is_not_lost() {
        let wake = ProcessWake::default();
        let revision = wake.revision();
        wake.notify();
        // Unbounded: regressing to a bare Condvar wait would hang this waiter.
        let other = wake.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            other.wait(revision, None);
            tx.send(()).unwrap();
        });
        let result = rx.recv_timeout(Duration::from_secs(2));
        wake.notify();
        thread.join().unwrap();
        result.unwrap();
    }
}
