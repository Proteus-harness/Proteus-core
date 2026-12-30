//! Idle HTTP model workers compete for retention, never for execution. Each
//! watcher owns its broker; losing a slot only wakes that same watcher.
use std::{
    collections::HashMap,
    num::NonZeroU16,
    sync::{Arc, Mutex},
};
use tokio::{sync::Notify, time::Instant};

// Distinct retention policies can coexist during a profile reload.
#[derive(Clone, Copy, Eq, Hash, PartialEq)]
struct Group([u8; 32], NonZeroU16);

struct Claim {
    finished: Instant,
    displaced: Arc<Notify>,
}

/// One table per HTTP server, with no credentials or runtime handles.
#[derive(Clone, Default)]
pub(crate) struct WarmModels(Arc<Mutex<HashMap<Group, Vec<Claim>>>>);

pub(crate) struct WarmWatch {
    models: WarmModels,
    held: Option<(Group, Arc<Notify>)>,
}

/// No HTTP pass (stdio) and a pass with no run (read-only HTTP) are distinct.
pub(crate) struct HttpIdle<'a> {
    pub last_run: Option<Instant>,
    pub budget: Option<&'a mut WarmWatch>,
}

impl WarmModels {
    pub(crate) fn watch(&self) -> WarmWatch {
        WarmWatch {
            models: self.clone(),
            held: None,
        }
    }
}

impl WarmWatch {
    /// Metadata reads can delay the idle deadline. Rank by the actual run,
    /// not arrival here, and never start a worker to fill an empty slot.
    pub(crate) fn claim(&mut self, route: [u8; 32], limit: NonZeroU16, finished: Instant) -> bool {
        debug_assert!(self.held.is_none());
        let group = Group(route, limit);
        let mut table = self.models.0.lock().unwrap();
        let claims = table.entry(group).or_default();
        if claims.len() == usize::from(limit.get()) {
            let (index, oldest) = claims
                .iter()
                .enumerate()
                .min_by_key(|(_, c)| c.finished)
                .expect("a full nonzero budget has a claim");
            if oldest.finished >= finished {
                return false;
            }
            // notify_one retains a permit even if the watcher is still finishing
            // other retirements and has not installed its deadline yet.
            claims.swap_remove(index).displaced.notify_one();
        }
        let displaced = Arc::new(Notify::new());
        claims.push(Claim {
            finished,
            displaced: displaced.clone(),
        });
        self.held = Some((group, displaced));
        true
    }

    pub(crate) async fn wait_until(&self, deadline: Instant) {
        let sleep = tokio::time::sleep_until(deadline);
        if let Some((_, displaced)) = &self.held {
            tokio::select! {
                _ = sleep => {},
                _ = displaced.notified() => {},
            }
        } else {
            sleep.await;
        }
    }

    pub(crate) fn clear(&mut self) {
        let Some((group, ticket)) = self.held.take() else {
            return;
        };
        let mut table = self.models.0.lock().unwrap();
        if let Some(claims) = table.get_mut(&group) {
            claims.retain(|c| !Arc::ptr_eq(&c.displaced, &ticket));
            if claims.is_empty() {
                table.remove(&group);
            }
        }
    }
}

impl Drop for WarmWatch {
    fn drop(&mut self) {
        self.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn displace_oldest_run_not_last_metadata_read_and_forget_dropped_watchers() {
        let models = WarmModels::default();
        let limit = NonZeroU16::new(2).unwrap();
        let now = Instant::now();
        let earlier = now - Duration::from_secs(1);
        let mut a = models.watch();
        let mut b = models.watch();
        let mut c = models.watch();
        assert!(a.claim([0; 32], limit, earlier));
        assert!(b.claim([0; 32], limit, earlier - Duration::from_secs(1)));
        assert!(!c.claim([0; 32], limit, earlier - Duration::from_secs(2)));
        assert!(c.claim([0; 32], limit, now));
        tokio::time::timeout(
            Duration::from_secs(1),
            b.wait_until(now + Duration::from_secs(90)),
        )
        .await
        .expect("displaced before wait began");
        b.clear();
        assert!(
            !b.claim([0; 32], limit, earlier),
            "ties keep existing owners"
        );
        drop(c);
        assert!(b.claim([0; 32], limit, earlier));
        drop((a, b));
        assert!(models.0.lock().unwrap().is_empty());
    }
}
