//! Own a single, bounded FIFO until its reader sees the terminal or a stopped producer.
use std::{num::NonZeroU32, sync::Arc};
use tokio::{
    sync::{Mutex, OwnedSemaphorePermit, Semaphore, mpsc},
    task::JoinHandle,
};

use crate::contracts::CancellationToken;
use uuid::Uuid;

#[derive(Debug)]
pub(super) enum FifoError {
    Pending,
    Active,
    Closed,
    Idle,
    UnknownCursor,
    MissingOutcome,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Frame<T, E> {
    Item(T),
    End(E),
}

impl<T, E> Frame<T, E> {
    pub(super) fn is_end(&self) -> bool {
        matches!(self, Self::End(_))
    }
}

// Capacity controls the number of frames; the permit controls their combined logical weight.
struct Queued<T, E> {
    frame: Frame<T, E>,
    _weight: OwnedSemaphorePermit,
}

pub(super) struct Sender<T, E> {
    items: mpsc::Sender<Queued<T, E>>,
    budget: Arc<Semaphore>,
    limit: usize,
}

impl<T, E> Sender<T, E> {
    pub(super) async fn send(&self, frame: Frame<T, E>, weight: usize) -> Result<(), FifoError> {
        // A legal frame larger than the budget can still be delivered, but only alone.
        let charge = weight.clamp(1, self.limit) as u32;
        let permit = tokio::select! {
            biased;
            _ = self.items.closed() => return Err(FifoError::Closed),
            permit = self.budget.clone().acquire_many_owned(charge) =>
                permit.map_err(|_| FifoError::Closed)?,
        };
        self.items
            .send(Queued {
                frame,
                _weight: permit,
            })
            .await
            .map_err(|_| FifoError::Closed)
    }

    #[cfg(test)]
    pub(super) fn is_closed(&self) -> bool {
        self.items.is_closed()
    }
}

pub(super) struct Fifo<T, E> {
    active: Mutex<Option<Active<T, E>>>,
    closing: CancellationToken,
}

struct Active<T, E> {
    id: Uuid,
    // Preserve abort-before-receiver-drop on natural cursor retirement.
    task: AbortOnDrop,
    items: mpsc::Receiver<Queued<T, E>>,
}

struct AbortOnDrop(JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl<T, E> Default for Fifo<T, E> {
    fn default() -> Self {
        Self {
            active: Mutex::new(None),
            closing: CancellationToken::new(),
        }
    }
}

impl<T, E> Fifo<T, E> {
    pub(super) fn is_active(&self) -> bool {
        self.active
            .try_lock()
            .map_or(true, |active| active.is_some())
    }

    pub(super) fn start(
        &self,
        capacity: usize,
        budget: NonZeroU32,
        start_producer: impl FnOnce(Sender<T, E>) -> JoinHandle<()>,
    ) -> Result<Uuid, FifoError> {
        let mut active = self.active.try_lock().map_err(|_| FifoError::Pending)?;
        if active.is_some() {
            return Err(FifoError::Active);
        }
        if self.closing.is_cancelled() {
            return Err(FifoError::Closed);
        }
        let id = Uuid::new_v4();
        let (sender, items) = mpsc::channel(capacity);
        let limit = (budget.get() as usize).min(Semaphore::MAX_PERMITS);
        let task = start_producer(Sender {
            items: sender,
            budget: Arc::new(Semaphore::new(limit)),
            limit,
        });
        *active = Some(Active {
            id,
            items,
            task: AbortOnDrop(task),
        });
        Ok(id)
    }

    pub(super) async fn next(&self, id: Uuid) -> Result<Frame<T, E>, FifoError> {
        let mut active = self.active.try_lock().map_err(|_| FifoError::Pending)?;
        let stream = active.as_mut().ok_or(FifoError::Idle)?;
        if stream.id != id {
            return Err(FifoError::UnknownCursor);
        }
        let item = tokio::select! {
            biased;
            _ = self.closing.cancelled() => return Err(FifoError::Closed),
            item = stream.items.recv() => item,
        };
        if item.as_ref().is_none_or(|item| item.frame.is_end()) {
            active.take();
        }
        item.map(|item| item.frame).ok_or(FifoError::MissingOutcome)
    }

    pub(super) async fn close(&self) -> bool {
        self.closing.cancel();
        let Some(Active {
            items, mut task, ..
        }) = self.active.lock().await.take()
        else {
            return false;
        };
        task.0.abort();
        // No reader will consume these frames after closure. Release their
        // payloads and permits while the aborted producer finishes cleanup.
        drop(items);
        let _ = (&mut task.0).await;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn close_releases_unread_frames_before_waiting_for_producer_cleanup() {
        use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

        struct Payload(Arc<AtomicBool>);
        impl Drop for Payload {
            fn drop(&mut self) {
                self.0.store(true, Relaxed);
            }
        }

        struct ProducerExit {
            freed: Arc<AtomicBool>,
            observed: Arc<AtomicBool>,
        }
        impl Drop for ProducerExit {
            fn drop(&mut self) {
                self.observed.store(self.freed.load(Relaxed), Relaxed);
            }
        }

        let fifo = Fifo::<Payload, ()>::default();
        let freed = Arc::new(AtomicBool::new(false));
        let observed = Arc::new(AtomicBool::new(false));
        let payload = Payload(freed.clone());
        let exit = ProducerExit {
            freed: freed.clone(),
            observed: observed.clone(),
        };
        let (queued, ready) = tokio::sync::oneshot::channel();
        fifo.start(1, NonZeroU32::new(1).unwrap(), |sender| {
            tokio::spawn(async move {
                let _exit = exit;
                sender.send(Frame::Item(payload), 1).await.unwrap();
                queued.send(()).unwrap();
                std::future::pending::<()>().await;
            })
        })
        .unwrap();
        ready.await.unwrap();
        assert!(!freed.load(Relaxed));
        assert!(fifo.close().await);
        assert!(freed.load(Relaxed));
        assert!(
            observed.load(Relaxed),
            "close kept the payload during producer cleanup"
        );
        assert!(!fifo.is_active());
    }

    #[tokio::test]
    async fn typed_end_retires_only_after_delivery() {
        #[derive(Debug, PartialEq, Eq)]
        struct Millivolts(u16);
        #[derive(Debug, PartialEq, Eq)]
        struct SampleCount(u8);

        let fifo = Fifo::default();
        let (queued, ready) = tokio::sync::oneshot::channel();
        let id = fifo
            .start(3, NonZeroU32::new(3).unwrap(), |sender| {
                tokio::spawn(async move {
                    sender.send(Frame::Item(Millivolts(102)), 1).await.unwrap();
                    sender.send(Frame::Item(Millivolts(103)), 1).await.unwrap();
                    sender.send(Frame::End(SampleCount(2)), 1).await.unwrap();
                    assert!(queued.send(()).is_ok());
                })
            })
            .unwrap();
        ready.await.unwrap();
        assert!(fifo.is_active());
        assert_eq!(fifo.next(id).await.unwrap(), Frame::Item(Millivolts(102)));
        assert!(fifo.is_active());
        assert_eq!(fifo.next(id).await.unwrap(), Frame::Item(Millivolts(103)));
        assert!(fifo.is_active());
        assert_eq!(fifo.next(id).await.unwrap(), Frame::End(SampleCount(2)));
        assert!(!fifo.is_active());
    }

    #[tokio::test]
    async fn producer_without_terminal_drains_before_releasing_the_cursor() {
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            let fifo = Fifo::default();
            let stopped = fifo
                .start(1, NonZeroU32::new(1).unwrap(), |sender| {
                    tokio::spawn(async move {
                        sender.send(Frame::Item(1200u16), 1).await.unwrap();
                    })
                })
                .unwrap();
            assert_eq!(fifo.next(stopped).await.unwrap(), Frame::Item(1200));
            assert!(fifo.is_active());
            assert!(matches!(
                fifo.next(stopped).await,
                Err(FifoError::MissingOutcome)
            ));
            assert!(!fifo.is_active());
            assert!(matches!(fifo.next(stopped).await, Err(FifoError::Idle)));

            let healthy = fifo
                .start(1, NonZeroU32::new(1).unwrap(), |sender| {
                    tokio::spawn(async move {
                        sender.send(Frame::End(0u8), 1).await.unwrap();
                    })
                })
                .unwrap();
            assert!(matches!(
                fifo.next(stopped).await,
                Err(FifoError::UnknownCursor)
            ));
            assert_eq!(fifo.next(healthy).await.unwrap(), Frame::End(0));
            assert!(!fifo.is_active());
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn full_budget_terminal_waits_for_both_earlier_items() {
        let fifo = Fifo::default();
        let (give, take) = tokio::sync::oneshot::channel();
        let id = fifo
            .start(5, NonZeroU32::new(5).unwrap(), |sender| {
                assert!(give.send(sender).is_ok());
                tokio::spawn(std::future::pending())
            })
            .unwrap();
        let sender = take.await.unwrap();
        sender.send(Frame::Item(10u8), 4).await.unwrap();
        sender.send(Frame::Item(11u8), 1).await.unwrap();
        let terminal = sender.send(Frame::End(2u8), 6);
        tokio::pin!(terminal);
        for expected in [10, 11] {
            tokio::select! {
                biased;
                _ = &mut terminal => panic!("terminal entered before the queue drained"),
                () = std::future::ready(()) => {}
            }
            assert_eq!(fifo.next(id).await.unwrap(), Frame::Item(expected));
        }
        terminal.await.unwrap();
        assert!(fifo.is_active());
        assert_eq!(fifo.next(id).await.unwrap(), Frame::End(2));
        assert!(!fifo.is_active());
    }

    #[tokio::test]
    async fn closing_measurements_wakes_a_receipt_waiting_for_charge() {
        #[derive(Debug)]
        struct Sample([u8; 3]);
        #[derive(Debug)]
        struct ReadReceipt;

        let fifo = Fifo::default();
        let mut sender = None;
        let cursor = fifo
            .start(2, NonZeroU32::new(3).unwrap(), |tx| {
                sender = Some(tx);
                tokio::spawn(std::future::pending())
            })
            .unwrap();
        let sender = sender.unwrap();
        let sample = Sample([2, 4, 8]);
        let bytes = sample.0.len();
        sender.send(Frame::Item(sample), bytes).await.unwrap();

        // A frame slot is free, but the sample owns all three charge units.
        let (waiting, pending) = tokio::sync::oneshot::channel();
        let receipt = tokio::spawn(async move {
            let send = sender.send(Frame::End(ReadReceipt), 1);
            tokio::pin!(send);
            assert!(futures_util::poll!(&mut send).is_pending());
            waiting.send(()).unwrap();
            send.await
        });
        pending.await.unwrap();
        assert!(fifo.close().await);
        assert!(matches!(
            tokio::time::timeout(std::time::Duration::from_secs(1), receipt)
                .await
                .expect("closing should wake the sender")
                .unwrap(),
            Err(FifoError::Closed)
        ));
        assert!(matches!(fifo.next(cursor).await, Err(FifoError::Idle)));
    }
}
