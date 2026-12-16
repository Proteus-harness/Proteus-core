use super::*;
use crate::domain::{EventContext, new_session_id, new_thread_id};

#[tokio::test]
async fn durable_filter_does_not_change_live_delivery_or_first_failure() {
    struct Live(PathBuf, bool, bool, StdMutex<Vec<EventEnvelope>>);
    #[async_trait::async_trait]
    impl EventSink for Live {
        async fn append(&self, envelope: EventEnvelope) -> Result<()> {
            if self.1 {
                let expected = serde_json::to_string(&envelope).unwrap();
                assert_eq!(
                    std::fs::read_to_string(&self.0).unwrap(),
                    format!("{expected}\n")
                );
            }
            self.3.lock().unwrap().push(envelope);
            anyhow::ensure!(!self.2, "live sink failed");
            Ok(())
        }
    }
    let envelope = EventEnvelope::new(
        EventContext::new(new_session_id(), new_thread_id(), None),
        1,
        Event::AssistantReasoningDelta {
            text: String::new(),
        },
    );
    let workspace = tempfile::tempdir().unwrap();
    for persist in [false, true] {
        for live_fails in [false, true] {
            for durable_fails in [false, true] {
                let path = workspace
                    .path()
                    .join(format!("{persist}-{live_fails}-{durable_fails}"));
                if durable_fails {
                    std::fs::create_dir(&path).unwrap();
                }
                let live = Arc::new(Live(
                    path.clone(),
                    persist && !durable_fails,
                    live_fails,
                    StdMutex::default(),
                ));
                let log = JsonlEventStore::new(path.clone(), persist, Some(live.clone()));
                let error = log
                    .append(envelope.clone())
                    .await
                    .err()
                    .map(|e| e.to_string());
                assert_eq!(*live.3.lock().unwrap(), [envelope.clone()]);
                if persist && durable_fails {
                    assert!(error.unwrap().starts_with("failed to open event log"));
                } else {
                    assert_eq!(error.as_deref(), live_fails.then_some("live sink failed"));
                }
                assert_eq!(path.is_file(), persist && !durable_fails);
            }
        }
    }
}

#[cfg(unix)]
#[tokio::test]
async fn event_sinks_share_only_the_live_gate_for_the_same_physical_path() {
    let workspace = tempfile::tempdir().unwrap();
    let real = workspace.path().join("real");
    std::fs::create_dir(&real).unwrap();
    let alias = workspace.path().join("alias");
    std::os::unix::fs::symlink(&real, &alias).unwrap();
    let first = JsonlEventStore::new(real.join("events.jsonl"), true, None);
    let second = JsonlEventStore::new(alias.join("events.jsonl"), true, None);
    assert!(Arc::ptr_eq(&first.lock, &second.lock));
    let lifetime = Arc::downgrade(&first.lock);
    let envelope = EventEnvelope::new(
        EventContext::new(new_session_id(), new_thread_id(), None),
        7,
        Event::AssistantReasoningDelta { text: "δ".into() },
    );
    let (a, b) = tokio::join!(
        first.append(envelope.clone()),
        second.append(envelope.clone())
    );
    a.unwrap();
    b.unwrap();
    let written = std::fs::read_to_string(real.join("events.jsonl")).unwrap();
    let expected = serde_json::to_string(&envelope).unwrap();
    assert_eq!(written.lines().collect::<Vec<_>>(), [&expected, &expected]);
    drop(first);
    assert!(lifetime.upgrade().is_some());
    drop(second);
    assert!(lifetime.upgrade().is_none());
}
