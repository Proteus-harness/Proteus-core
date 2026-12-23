use super::*;
use http_body_util::BodyExt;
use proteus_contracts::{
    contracts::{
        SessionStorage, SessionStorageRequest as Request, SessionStorageResponse as Response,
        StorageRevision, StorageSessionDescriptor, StorageSnapshot,
    },
    domain::{SessionUsageSnapshot, new_session_id},
};
use std::{
    future::Future,
    sync::atomic::{AtomicUsize, Ordering},
    task::Poll,
    time::Duration,
};
use tokio::sync::oneshot;

struct Paused {
    session: SessionLocator,
    snapshots: AtomicUsize,
    ledgers: AtomicUsize,
    confirmations: AtomicUsize,
    pause: Mutex<Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>>,
}

#[async_trait::async_trait]
impl SessionStorage for Paused {
    fn supports_display_tail(&self) -> bool {
        true
    }

    async fn execute(&self, request: Request) -> Result<Response> {
        self.execute_blocking(request)
    }

    fn execute_blocking(&self, request: Request) -> Result<Response> {
        Ok(match request {
            Request::Open { path } => Response::Session {
                descriptor: StorageSessionDescriptor {
                    session: self.session.clone(),
                    local_path: Some(path),
                    workspace_path: "/workspace".into(),
                    parent_session_id: None,
                    record_location: None,
                    created_at_ms: 0,
                    updated_at_ms: 0,
                },
            },
            Request::ReadCache { .. } => Response::Metadata { document: None },
            Request::OpenSnapshot { session } => {
                self.snapshots.fetch_add(1, Ordering::SeqCst);
                let pause = self.pause.lock().unwrap().take();
                if let Some((entered, release)) = pause {
                    entered.send(()).unwrap();
                    release.blocking_recv()?;
                }
                Response::Snapshot {
                    snapshot: StorageSnapshot {
                        session,
                        snapshot_id: "pin".into(),
                        revision: StorageRevision::default(),
                        content_sha256: "a".repeat(64),
                    },
                }
            }
            Request::ReadUsage { snapshot } => {
                self.ledgers.fetch_add(1, Ordering::SeqCst);
                Response::Usage {
                    usage: SessionUsageSnapshot {
                        session_id: snapshot.session.session_id,
                        revision: 0,
                        latest_turn_id: None,
                        requests: vec![],
                    },
                }
            }
            Request::ReleaseSnapshot { .. } => Response::Done,
            Request::ReadDisplayTail {
                source: Some(source),
                ..
            } => {
                self.confirmations.fetch_add(1, Ordering::SeqCst);
                assert_eq!(source.session, self.session);
                Response::DisplayTail {
                    records: vec![],
                    source_matches: true,
                }
            }
            _ => anyhow::bail!("unexpected summary request: {request:?}"),
        })
    }
}

#[tokio::test]
async fn abandoned_summary_keeps_one_worker_and_retries_reuse_its_verified_result() {
    let (entered, started) = oneshot::channel();
    let (release, paused) = oneshot::channel();
    let backend = Arc::new(Paused {
        session: SessionLocator {
            session_id: new_session_id(),
            key: "generation".into(),
        },
        snapshots: AtomicUsize::new(0),
        ledgers: AtomicUsize::new(0),
        confirmations: AtomicUsize::new(0),
        pause: Mutex::new(Some((entered, paused))),
    });
    // A cold reader shares handles with the live session, but an idle
    // summary must not wait behind its writer or block it during replay.
    let live = SessionStore::open(backend.clone(), "/summary".into()).unwrap();
    let _writer = live.pause_writes_for_test().await;
    let reads = SummaryReads::default();
    let read = |previous| {
        let store = SessionStore::open(backend.clone(), "/summary".into()).unwrap();
        reads.read(store, Options::parse(None).unwrap().0, previous)
    };
    let mut leader = Box::pin(read(None));
    assert!(
        std::future::poll_fn(|cx| Poll::Ready(leader.as_mut().poll(cx)))
            .await
            .is_pending()
    );
    tokio::time::timeout(Duration::from_secs(5), started)
        .await
        .unwrap()
        .unwrap();
    drop(leader);

    let mut queued = vec![];
    for _ in 0..7 {
        let mut waiter = Box::pin(read(None));
        assert!(
            std::future::poll_fn(|cx| Poll::Ready(waiter.as_mut().poll(cx)))
                .await
                .is_pending()
        );
        queued.push(waiter);
    }
    let excess = tokio::time::timeout(Duration::from_secs(5), read(None))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(excess.status(), StatusCode::TOO_MANY_REQUESTS);
    let retry = queued.remove(0);
    let follower = queued.remove(0);
    drop(queued);
    release.send(()).unwrap();
    let collect = async |response: HttpResponse| {
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice::<serde_json::Value>(&body).unwrap()
    };
    let result = collect(retry.await.unwrap()).await;
    assert_eq!(result["requests"], 0);
    assert_eq!(collect(follower.await.unwrap()).await, result);
    let (_, tag) = result["revision"]
        .as_str()
        .unwrap()
        .split_once('.')
        .unwrap();
    let unchanged = collect(read(Some(tag.to_owned())).await.unwrap()).await;
    assert_eq!(unchanged, serde_json::json!({"unchanged":true}));
    assert_eq!(backend.snapshots.load(Ordering::SeqCst), 1);
    assert_eq!(backend.ledgers.load(Ordering::SeqCst), 1);
    assert_eq!(backend.confirmations.load(Ordering::SeqCst), 2);
}

#[test]
fn usage_summary_gates_are_generation_bound_and_never_evict_active_reads() {
    let reads = SummaryReads::default();
    let session_id = new_session_id();
    let generation = |n: usize| SessionLocator {
        session_id,
        key: format!("generation-{n}"),
    };
    let first = reads.admit(&generation(0)).unwrap();
    let second = reads.admit(&generation(1)).unwrap();
    assert!(!Arc::ptr_eq(&first, &second));
    for i in 2..80 {
        drop(reads.admit(&generation(i)).unwrap());
    }
    assert_eq!(reads.0.lock().unwrap().len(), 32);
    assert!(Arc::ptr_eq(&first, &reads.admit(&generation(0)).unwrap()));
    assert!(Arc::ptr_eq(&second, &reads.admit(&generation(1)).unwrap()));
}
