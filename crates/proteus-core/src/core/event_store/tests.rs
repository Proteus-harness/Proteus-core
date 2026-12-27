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

#[test]
fn submitted_append_keeps_its_gate_until_the_write_finishes() {
    // Park the only blocking worker so the first append is submitted but
    // cannot open the file before its async waiter is dropped.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .max_blocking_threads(1)
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let (release, parked) = std::sync::mpsc::channel::<()>();
        let (started, ready) = tokio::sync::oneshot::channel();
        let blocker = tokio::task::spawn_blocking(move || {
            let _ = started.send(());
            let _ = parked.recv();
        });
        ready.await.unwrap();

        let workspace = tempfile::tempdir().unwrap();
        let path = workspace.path().join("events.jsonl");
        let first = JsonlEventStore::new(path.clone(), true, None);
        let second = JsonlEventStore::new(path.clone(), true, None);
        let context = EventContext::new(new_session_id(), new_thread_id(), None);
        let left = EventEnvelope::new(
            context.clone(),
            1,
            Event::AssistantReasoningDelta {
                text: "界".repeat(1 << 20),
            },
        );
        let right = EventEnvelope::new(
            context,
            2,
            Event::AssistantReasoningDelta {
                text: "following record".into(),
            },
        );
        let mut append = Box::pin(first.append(left.clone()));
        assert!(futures_util::poll!(&mut append).is_pending());
        drop(append);
        assert!(!path.exists());
        let still_owned = second.lock.try_lock().is_err();
        drop(release);
        blocker.await.unwrap();
        assert!(still_owned, "dropping the waiter released the write gate");
        second.append(right.clone()).await.unwrap();

        let written = std::fs::read_to_string(path).unwrap();
        assert!(written.ends_with('\n'));
        let rows = written
            .lines()
            .map(serde_json::from_str::<EventEnvelope>)
            .collect::<std::result::Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(rows, [left, right]);
    });
}

#[tokio::test]
async fn appends_follow_log_rotation_and_recreate_removed_parents() {
    let workspace = tempfile::tempdir().unwrap();
    let parent = workspace.path().join("log");
    let path = parent.join("events.jsonl");
    let retired = workspace.path().join("retired.jsonl");
    let store = JsonlEventStore::new(path.clone(), true, None);
    let context = EventContext::new(new_session_id(), new_thread_id(), None);
    let event = |n| {
        EventEnvelope::new(
            context.clone(),
            n,
            Event::AssistantReasoningDelta {
                text: n.to_string(),
            },
        )
    };
    let expect = |path: &Path, event: &EventEnvelope| {
        let line = std::fs::read_to_string(path).unwrap();
        assert_eq!(line, format!("{}\n", serde_json::to_string(event).unwrap()));
    };

    let first = event(1);
    let second = event(2);
    let third = event(3);
    store.append(first.clone()).await.unwrap();
    std::fs::rename(&path, &retired).unwrap();
    store.append(second.clone()).await.unwrap();
    expect(&retired, &first);
    expect(&path, &second);
    std::fs::remove_file(&path).unwrap();
    std::fs::remove_dir(&parent).unwrap();
    store.append(third.clone()).await.unwrap();
    expect(&retired, &first);
    expect(&path, &third);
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

#[cfg(unix)]
#[tokio::test]
async fn aliases_share_one_append_owner_even_before_nested_log_directory_exists() {
    let workspace = tempfile::tempdir().unwrap();
    let real = workspace.path().join("project");
    std::fs::create_dir(&real).unwrap();
    let alias = workspace.path().join("project-link");
    std::os::unix::fs::symlink(&real, &alias).unwrap();

    let first = JsonlEventStore::new(real.join("output/trace/events.jsonl"), true, None);
    let second = JsonlEventStore::new(alias.join("output/trace/events.jsonl"), true, None);
    let different = JsonlEventStore::new(alias.join("output/trace/other.jsonl"), true, None);
    assert!(!real.join("output").exists());
    assert!(!Arc::ptr_eq(&first.lock, &different.lock));
    let guard = first.lock.lock().await;
    assert_eq!(
        (
            Arc::ptr_eq(&first.lock, &second.lock),
            second.lock.try_lock().is_err()
        ),
        (true, true),
        "two spellings of a new nested log must serialize before directory creation"
    );

    let context = EventContext::new(new_session_id(), new_thread_id(), None);
    let left = EventEnvelope::new(
        context.clone(),
        1,
        Event::AssistantReasoningDelta {
            text: "first".into(),
        },
    );
    let right = EventEnvelope::new(
        context,
        2,
        Event::AssistantReasoningDelta {
            text: "second".into(),
        },
    );
    let mut a = Box::pin(first.append(left.clone()));
    let mut b = Box::pin(second.append(right.clone()));
    assert!(futures_util::poll!(&mut a).is_pending());
    assert!(futures_util::poll!(&mut b).is_pending());
    assert!(!real.join("output").exists());
    drop(guard);
    let (a, b) = tokio::join!(a, b);
    a.unwrap();
    b.unwrap();

    let reopened = JsonlEventStore::new(real.join("output/trace/events.jsonl"), true, None);
    assert!(Arc::ptr_eq(&first.lock, &reopened.lock));
    let written = std::fs::read_to_string(alias.join("output/trace/events.jsonl")).unwrap();
    let rows = written
        .lines()
        .map(serde_json::from_str::<EventEnvelope>)
        .collect::<std::result::Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(rows, [left, right]);
}

#[tokio::test]
async fn large_completed_event_is_logged_verbatim_without_doubling_output() {
    let envelope = EventEnvelope::new(
        EventContext::new(new_session_id(), new_thread_id(), None),
        7,
        Event::AssistantMessageCompleted {
            message_id: crate::domain::new_message_id(),
            phase: None,
            text: format!("prefix 🦀\n{}\nend", "x".repeat(2 * 1024 * 1024)),
        },
    );
    let mut expected = serde_json::to_vec(&envelope).unwrap();
    expected.push(b'\n');
    let encoded = encode_log_line(&envelope).unwrap();
    assert!(encoded == expected);
    assert!(encoded.capacity() - encoded.len() <= 4 * 1024);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("nested/events.jsonl");
    let sink = JsonlEventStore::new(path.clone(), false, None);
    sink.append(envelope.clone()).await.unwrap();
    sink.append(envelope.clone()).await.unwrap();
    let written = std::fs::read(path).unwrap();
    assert!(written == [expected.as_slice(), expected.as_slice()].concat());
    let decoded = written
        .split(|&byte| byte == b'\n')
        .filter(|line| !line.is_empty())
        .map(serde_json::from_slice::<EventEnvelope>)
        .collect::<serde_json::Result<Vec<_>>>()
        .unwrap();
    assert!(decoded == [envelope.clone(), envelope]);
}

#[test]
fn a_newline_does_not_double_a_full_escaped_record() {
    let mut envelope = EventEnvelope::new(
        EventContext::new(new_session_id(), new_thread_id(), None),
        7,
        Event::AssistantMessageCompleted {
            message_id: crate::domain::new_message_id(),
            phase: None,
            text: String::new(),
        },
    );
    const JSON_LEN: usize = 256 * 1024;
    let body = JSON_LEN - serde_json::to_vec(&envelope).unwrap().len();
    let Event::AssistantMessageCompleted { text, .. } = &mut envelope.event else {
        unreachable!();
    };
    *text = "\n".repeat(body / 2);
    if body % 2 != 0 {
        text.push('x');
    }
    let mut expected = serde_json::to_vec(&envelope).unwrap();
    assert_eq!((expected.len(), expected.capacity()), (JSON_LEN, JSON_LEN));
    expected.push(b'\n');
    let actual = encode_log_line(&envelope).unwrap();
    assert!(actual == expected);
    assert_eq!(actual.capacity(), JSON_LEN + 1);
}
