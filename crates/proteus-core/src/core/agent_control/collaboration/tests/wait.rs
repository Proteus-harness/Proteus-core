use super::*;

fn queue_completion(control: &CollaborationControl, host: Arc<TestHost>, task: &str) {
    let reservation = control.reserve(host.session_id, task, "explore").unwrap();
    let handle = AgentControlHandle::new(new_call_id(), "explore", new_thread_id());
    control
        .attach(
            host.session_id,
            &reservation.path,
            reservation.generation,
            handle,
            host.clone(),
        )
        .unwrap();
    control.complete(
        host.session_id,
        &reservation.path,
        reservation.generation,
        Ok(AgentControlResult::new(
            task,
            AgentLifecycleStatus::Completed,
        )),
    );
}

#[tokio::test]
async fn competing_waiter_keeps_waiting_after_another_consumer_takes_the_update() {
    let control = CollaborationControl::default();
    let host = Arc::new(TestHost::new(new_session_id()));
    let wait = WaitAgentTool(ToolBinding::new(30_000, control.clone()));
    let ctx = context(host.clone());
    let first_call = call("wait_agent", json!({"timeout_ms":30_000}));
    let second_call = call("wait_agent", json!({"timeout_ms":30_000}));
    let mut first = Box::pin(wait.invoke(&first_call, ctx.clone()));
    let mut second = Box::pin(wait.invoke(&second_call, ctx.clone()));
    assert!(futures_util::poll!(first.as_mut()).is_pending());
    assert!(futures_util::poll!(second.as_mut()).is_pending());

    queue_completion(&control, host.clone(), "first");
    let first_result = output(&first.await.unwrap());
    assert_eq!(first_result["timed_out"], false);
    assert_eq!(first_result["agents"].as_array().unwrap().len(), 1);
    assert_eq!(first_result["agents"][0]["path"], "/root/first");
    // Both waiters received the broadcast; the second no longer owns a record.
    assert!(futures_util::poll!(second.as_mut()).is_pending());

    queue_completion(&control, host, "second");
    let second_result = output(&second.await.unwrap());
    assert_eq!(second_result["timed_out"], false);
    assert_eq!(second_result["agents"].as_array().unwrap().len(), 1);
    assert_eq!(second_result["agents"][0]["path"], "/root/second");
    let empty = wait
        .invoke(&call("wait_agent", json!({"timeout_ms":0})), ctx)
        .await
        .unwrap();
    assert_eq!(output(&empty)["timed_out"], true);
}

#[tokio::test]
async fn canceled_wait_does_not_consume_the_child_completion_during_settlement() {
    let control = CollaborationControl::default();
    let host = Arc::new(TestHost::new(new_session_id()));
    let wait = WaitAgentTool(ToolBinding::new(30_000, control.clone()));
    let mut canceled = context(host.clone());
    let cancellation = CancellationToken::new();
    canceled.cancellation = cancellation.clone();
    let call_wait = call("wait_agent", json!({"timeout_ms":30_000}));
    let mut abandoned = Box::pin(wait.invoke(&call_wait, canceled.clone()));
    assert!(futures_util::poll!(abandoned.as_mut()).is_pending());

    // BoundTools signals the token and then polls the tool again to settle.
    // The independently running child can finish between those two actions.
    cancellation.cancel();
    queue_completion(&control, host.clone(), "finished");
    assert!(
        matches!(
            futures_util::poll!(abandoned.as_mut()),
            std::task::Poll::Ready(Err(error)) if error.to_string().contains("wait_agent canceled")
        ),
        "a canceled waiter must not take a newly available child completion"
    );

    let poll = call("wait_agent", json!({"timeout_ms":0}));
    assert!(wait.invoke(&poll, canceled).await.is_err());
    let next = wait
        .invoke(&poll, context(host.clone()))
        .await
        .expect("new waiter");
    let value = output(&next);
    assert_eq!(value["timed_out"], false);
    assert_eq!(value["agents"].as_array().unwrap().len(), 1);
    assert_eq!(value["agents"][0]["path"], "/root/finished");
    let empty = wait.invoke(&poll, context(host)).await.unwrap();
    assert_eq!(output(&empty)["timed_out"], true);
}
