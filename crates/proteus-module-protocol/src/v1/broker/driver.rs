//! A released subprocess needs no dedicated OS thread. Keep its generation,
//! queues, and retired metadata together until either lane sees more traffic.
use super::{ControlCommand, LoopState, RootCommand, signal::CommandReceiver};
use std::sync::{Arc, Mutex, Weak, atomic::AtomicBool};
use std::thread::{self, JoinHandle};

pub(super) struct Driver {
    pub(super) state: LoopState,
    pub(super) root: CommandReceiver<RootCommand>,
    pub(super) control: CommandReceiver<ControlCommand>,
    pub(super) stopped: Arc<AtomicBool>,
}

#[derive(Default)]
pub(in crate::v1) struct Slot {
    running: Option<JoinHandle<()>>,
    parked: Option<Box<Driver>>,
}

impl Slot {
    pub(super) fn start(driver: Driver) -> std::io::Result<Arc<Mutex<Self>>> {
        let slot = Arc::new(Mutex::new(Self::default()));
        Self::launch(
            &slot,
            slot.lock().expect("component thread"),
            Box::new(driver),
        )?;
        Ok(slot)
    }

    pub(in crate::v1) fn resume(slot: &Weak<Mutex<Self>>) {
        let Some(slot) = slot.upgrade() else { return };
        let mut guard = slot.lock().expect("component thread");
        if guard.running.is_some()
            && let Some(driver) = guard.parked.take()
        {
            // On failure the disconnected receivers settle every outstanding ack.
            let _ = Self::launch(&slot, guard, driver);
        }
    }

    fn launch(
        slot: &Arc<Mutex<Self>>,
        mut guard: std::sync::MutexGuard<'_, Self>,
        driver: Box<Driver>,
    ) -> std::io::Result<()> {
        // A queued dispatcher can itself own the final broker reference. Even
        // on spawn failure, drop the receivers only *outside* the slot lock.
        let (tx, rx) = std::sync::mpsc::sync_channel::<Box<Driver>>(1);
        let owner = Arc::downgrade(slot);
        let thread = thread::Builder::new()
            .name(format!(
                "component-v1-{}",
                driver.state.binding.component_id()
            ))
            .spawn(move || {
                if let Ok(driver) = rx.recv() {
                    driver.run(owner);
                }
            });
        match thread {
            Ok(handle) => guard.running = Some(handle),
            Err(error) => {
                guard.running = None;
                drop(guard);
                return Err(error);
            }
        }
        drop(guard);
        let _ = tx.send(driver);
        Ok(())
    }

    pub(super) fn shutdown(&mut self) -> Option<JoinHandle<()>> {
        let handle = self.running.take();
        // No worker, pending requests or callbacks can be owned while parked.
        // Do not start a thread just to send Shutdown to an empty loop.
        if self.parked.is_some() { None } else { handle }
    }

    #[cfg(test)]
    pub(super) fn is_parked(&self) -> bool {
        self.parked.is_some() && self.running.as_ref().is_some_and(|h| h.is_finished())
    }

    #[cfg(test)]
    pub(super) fn active(thread: JoinHandle<()>) -> Arc<Mutex<Self>> {
        Arc::new(Mutex::new(Self {
            running: Some(thread),
            parked: None,
        }))
    }
}

impl Driver {
    fn run(mut self: Box<Self>, slot: Weak<Mutex<Slot>>) {
        while let Some(observed) = self.state.run(&self.root, &self.control, &self.stopped) {
            self.root.on_resume(&slot);
            self.control.on_resume(&slot);
            let Some(owner) = slot.upgrade() else { break };
            let mut guard = owner.lock().expect("component thread");
            // Notifications before this check change the revision. Later
            // ones take the same lock and pick up the parked driver.
            if guard.running.is_some() && self.state.wake.revision() == observed {
                guard.parked = Some(self);
                return;
            }
        }
    }
}
