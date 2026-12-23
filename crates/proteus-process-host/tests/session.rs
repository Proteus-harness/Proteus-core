use std::{
    collections::BTreeSet,
    env,
    io::{self, BufReader, Write},
    sync::{
        Arc, Barrier,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::{Result, anyhow};
use proteus_process_host::{
    ContentLengthFraming, DEFAULT_ENV_ALLOWLIST, Framing, NewlineJsonFraming, ProcessHost,
    ProcessSession, ProcessSpec, ProcessTransport, ProcessTransportLimits, ProcessWake,
    ReceiveFrameError, ReceiveLimits, SendFrameError,
};
use serde_json::{Value, json};

const SHORT_TIMEOUT: Duration = Duration::from_millis(500);

fn main() {
    let result = if env::args().nth(1).as_deref() == Some("__mock_child") {
        run_mock_child()
    } else {
        run_tests()
    };
    if let Err(error) = result {
        eprintln!("{error:?}");
        std::process::exit(1);
    }
}

type NamedTest = (&'static str, fn() -> Result<()>);

fn run_tests() -> Result<()> {
    let tests: &[NamedTest] = &[
        (
            "host_notification_timeout_resets_generation_but_raw_timeout_does_not",
            host_notification_timeout_resets_generation_but_raw_timeout_does_not,
        ),
        (
            "sequential_outbound_params_reach_both_writers_without_copy",
            sequential_outbound_params_reach_both_writers_without_copy,
        ),
        (
            "request_response_newline_framing",
            request_response_newline_framing,
        ),
        (
            "request_response_content_length_framing",
            request_response_content_length_framing,
        ),
        (
            "owned_results_are_moved_from_the_decoded_frame",
            owned_results_are_moved_from_the_decoded_frame,
        ),
        ("raw_frame_round_trip", raw_frame_round_trip),
        (
            "request_deadline_covers_blocked_stdin",
            request_deadline_covers_blocked_stdin,
        ),
        (
            "raw_timeout_does_not_terminate_child",
            raw_timeout_does_not_terminate_child,
        ),
        (
            "wait_notification_skips_same_method_worker_requests",
            wait_notification_skips_same_method_worker_requests,
        ),
        (
            "duplex_transport_serializes_concurrent_frames",
            duplex_transport_serializes_concurrent_frames,
        ),
        (
            "control_frames_overtake_queued_data",
            control_frames_overtake_queued_data,
        ),
        (
            "queued_data_can_be_canceled_before_write",
            queued_data_can_be_canceled_before_write,
        ),
        (
            "shutdown_does_not_mark_unclaimed_writes_started",
            shutdown_does_not_mark_unclaimed_writes_started,
        ),
        (
            "writer_frame_and_byte_limits_are_enforced",
            writer_frame_and_byte_limits_are_enforced,
        ),
        (
            "completed_frames_release_credit_before_following_admission",
            completed_frames_release_credit_before_following_admission,
        ),
        (
            "writer_exact_lengths_cover_escaping_and_error_precedence",
            writer_exact_lengths_cover_escaping_and_error_precedence,
        ),
        (
            "slow_transport_consumer_remains_receive_bounded",
            slow_transport_consumer_remains_receive_bounded,
        ),
        (
            "receive_backpressure_delivers_the_entire_burst_in_order",
            receive_backpressure_delivers_the_entire_burst_in_order,
        ),
        (
            "idle_transport_termination_joins_with_writer_clone_alive",
            idle_transport_termination_joins_with_writer_clone_alive,
        ),
        (
            "terminate_wakes_reader_and_exit_waiters",
            terminate_wakes_reader_and_exit_waiters,
        ),
        #[cfg(unix)]
        (
            "terminate_kills_descendants_holding_stdio",
            terminate_kills_descendants_holding_stdio,
        ),
        #[cfg(target_os = "linux")]
        (
            "natural_exit_cleans_descendants_before_reaping",
            natural_exit_cleans_descendants_before_reaping,
        ),
        #[cfg(target_os = "linux")]
        (
            "lazy_restart_after_natural_exit_with_descendant_pipes",
            lazy_restart_after_natural_exit_with_descendant_pipes,
        ),
        (
            "host_terminate_interrupts_blocked_request",
            host_terminate_interrupts_blocked_request,
        ),
        (
            "raw_receive_drains_exited_newline_generation",
            raw_receive_drains_exited_newline_generation,
        ),
        (
            "raw_receive_drains_exited_content_length_generation",
            raw_receive_drains_exited_content_length_generation,
        ),
        (
            "notifications_buffered_during_request_and_drained",
            notifications_buffered_during_request_and_drained,
        ),
        (
            "wait_notification_receives_requested_method",
            wait_notification_receives_requested_method,
        ),
        #[cfg(unix)]
        (
            "clean_exit_leaves_the_last_stdout_frame_readable",
            clean_exit_leaves_the_last_stdout_frame_readable,
        ),
        (
            "abnormal_exit_still_stops_a_pending_read",
            abnormal_exit_still_stops_a_pending_read,
        ),
        (
            "timeout_kills_child_and_returns_error",
            timeout_kills_child_and_returns_error,
        ),
        (
            "lazy_restart_after_child_exit",
            lazy_restart_after_child_exit,
        ),
        (
            "host_restarts_the_exact_failed_rpc_session",
            host_restarts_the_exact_failed_rpc_session,
        ),
        (
            "explicit_terminate_and_reset_restart_child",
            explicit_terminate_and_reset_restart_child,
        ),
        (
            "initializer_runs_once_per_generation",
            initializer_runs_once_per_generation,
        ),
        (
            "receive_frame_count_bounds_notification_backlog",
            receive_frame_count_bounds_notification_backlog,
        ),
        (
            "receive_aggregate_bytes_bound_notification_backlog",
            receive_aggregate_bytes_bound_notification_backlog,
        ),
        (
            "invalid_receive_limits_fail_before_spawn",
            invalid_receive_limits_fail_before_spawn,
        ),
        (
            "process_spec_clears_unlisted_environment",
            process_spec_clears_unlisted_environment,
        ),
        (
            "process_spec_allowlists_parent_environment",
            process_spec_allowlists_parent_environment,
        ),
        #[cfg(unix)]
        (
            "clean_child_exit_keeps_claimed_write_completion",
            clean_child_exit_keeps_claimed_write_completion,
        ),
        #[cfg(unix)]
        (
            "abnormal_child_exit_still_interrupts_claimed_write_wait",
            abnormal_child_exit_still_interrupts_claimed_write_wait,
        ),
        #[cfg(unix)]
        (
            "abandoned_writer_completion_does_not_wait_for_dead_writer",
            abandoned_writer_completion_does_not_wait_for_dead_writer,
        ),
        (
            "process_spec_rejects_invalid_environment",
            process_spec_rejects_invalid_environment,
        ),
    ];

    let mut failed = 0usize;
    for (name, test) in tests {
        print!("test {name} ... ");
        io::stdout().flush()?;
        match test() {
            Ok(()) => println!("ok"),
            Err(error) => {
                failed += 1;
                println!("FAILED");
                eprintln!("{name}: {error:?}");
            }
        }
    }
    if failed > 0 {
        return Err(anyhow!("{failed} process-host session test(s) failed"));
    }
    Ok(())
}

fn sequential_outbound_params_reach_both_writers_without_copy() -> Result<()> {
    #[derive(Clone)]
    struct Observed<F> {
        framing: F,
        written: std::sync::mpsc::Sender<(usize, Vec<u8>)>,
    }
    impl<F: Framing> Framing for Observed<F> {
        fn write_frame<W: Write>(&self, writer: &mut W, message: &Value) -> Result<()> {
            let text = message
                .pointer("/params/parts/0/text")
                .unwrap()
                .as_str()
                .unwrap();
            self.written
                .send((text.as_ptr() as usize, serde_json::to_vec(message)?))?;
            self.framing.write_frame(writer, message)
        }

        fn read_frame<R: io::BufRead>(&self, reader: &mut R) -> Result<Value> {
            self.framing.read_frame(reader)
        }
    }

    fn check<F: Framing>(mode: &str, framing: F) -> Result<[bool; 2]> {
        let (written, observed) = std::sync::mpsc::channel();
        let mut session = ProcessSession::spawn(&mock_spec(mode)?, Observed { framing, written })?;
        let timeout = Duration::from_secs(2);
        let mut retained = [false; 2];
        for (index, method) in ["echo", "send_notifications"].into_iter().enumerate() {
            let params = json!({
                "parts": [{"text":"Привет 🦀\n\"\\".repeat(8_192)}],
                "options":{"stream": false},
            });
            let text = params.pointer("/parts/0/text").unwrap().as_str().unwrap();
            let address = text.as_ptr() as usize;
            let expected = if index == 0 {
                json!({"jsonrpc":"2.0","id":1,"method":method,"params":params})
            } else {
                json!({"jsonrpc":"2.0","method":method,"params":params})
            };
            if index == 0 {
                let echoed = session.request(method, params, timeout)?;
                assert_eq!(echoed, expected["params"]);
            } else {
                session.notify(method, params)?;
                let received = session.wait_notification("mock/target", timeout)?;
                assert_eq!(received["params"]["order"], 2);
            }
            let (encoded_address, encoded) = observed.recv_timeout(timeout)?;
            assert_eq!(encoded, serde_json::to_vec(&expected)?);
            retained[index] = encoded_address == address;
        }
        Ok(retained)
    }

    let newline = check("newline", NewlineJsonFraming::default())?;
    let content_length = check("content-length", ContentLengthFraming::default())?;
    eprintln!(
        "input params allocation reused (request/notification): newline={newline:?} content-length={content_length:?}"
    );
    assert_eq!(
        newline,
        [true, true],
        "sequential writer recopied the payload"
    );
    assert_eq!(
        content_length,
        [true, true],
        "sequential writer recopied the payload"
    );
    Ok(())
}

fn request_response_newline_framing() -> Result<()> {
    let spec = mock_spec("newline")?;
    let mut session = ProcessSession::spawn(&spec, NewlineJsonFraming::default())?;

    let response = session.request("echo", json!({ "answer": 42 }), SHORT_TIMEOUT)?;

    assert_eq!(response, json!({ "answer": 42 }));
    Ok(())
}

fn request_response_content_length_framing() -> Result<()> {
    let spec = mock_spec("content-length")?;
    let mut session = ProcessSession::spawn(&spec, ContentLengthFraming::default())?;

    let response = session.request("echo", json!({ "answer": 42 }), SHORT_TIMEOUT)?;

    assert_eq!(response, json!({ "answer": 42 }));
    Ok(())
}

fn owned_results_are_moved_from_the_decoded_frame() -> Result<()> {
    #[derive(Clone)]
    struct ObserveResult<F> {
        framing: F,
        decoded: Arc<AtomicUsize>,
    }

    impl<F: Framing> Framing for ObserveResult<F> {
        fn write_frame<W: Write>(&self, writer: &mut W, message: &Value) -> Result<()> {
            self.framing.write_frame(writer, message)
        }

        fn read_frame<R: io::BufRead>(&self, reader: &mut R) -> Result<Value> {
            let frame = self.framing.read_frame(reader)?;
            if let Some(text) = frame
                .pointer("/result/hover/0/text")
                .and_then(Value::as_str)
            {
                self.decoded
                    .store(text.as_ptr() as usize, Ordering::Release);
            }
            Ok(frame)
        }
    }

    fn exercise<F: Framing>(mode: &str, framing: F) -> Result<bool> {
        let decoded = Arc::new(AtomicUsize::new(0));
        let mut session = ProcessSession::spawn(
            &mock_spec(mode)?,
            ObserveResult {
                framing,
                decoded: decoded.clone(),
            },
        )?;
        let timeout = Duration::from_secs(5);
        let body = "Rust hover: определение 🦀
"
        .repeat(12_288);
        let expected = json!({"hover": [{"text": body}]});
        let result = session.request("notify_then_echo", expected.clone(), timeout)?;
        assert_eq!(result, expected);
        let text = result
            .pointer("/hover/0/text")
            .and_then(Value::as_str)
            .unwrap();
        let original_allocation = decoded.load(Ordering::Acquire);
        assert_ne!(original_allocation, 0);
        let reused = text.as_ptr() as usize == original_allocation;
        let notifications = session.drain_notifications();
        assert_eq!(notifications.len(), 1);
        assert_eq!(notifications[0]["method"], "mock/during_request");
        assert_eq!(session.request("echo", Value::Null, timeout)?, Value::Null);
        let error = session
            .request("not_a_fixture_method", Value::Null, timeout)
            .unwrap_err();
        assert!(error.to_string().starts_with("JSON-RPC error response:"));
        assert!(
            error
                .to_string()
                .contains("unknown method: not_a_fixture_method")
        );
        assert_eq!(session.request("echo", json!(42), timeout)?, json!(42));
        println!(
            "{mode}: {}-byte result string kept its allocation: {reused}",
            text.len()
        );
        Ok(reused)
    }

    let reused = [
        exercise("newline", NewlineJsonFraming::default())?,
        exercise("content-length", ContentLengthFraming::default())?,
    ];
    anyhow::ensure!(
        reused == [true, true],
        "decoded result storage was duplicated: {reused:?}"
    );
    Ok(())
}

fn raw_frame_round_trip() -> Result<()> {
    let spec = mock_spec("newline")?;
    let host = ProcessHost::new(spec, NewlineJsonFraming::default());

    assert_eq!(host.try_recv_frame()?, None);
    host.send_frame(json!({
        "jsonrpc": "2.0",
        "id": "raw-1",
        "method": "echo",
        "params": { "raw": true }
    }))?;
    let response = host.recv_frame(SHORT_TIMEOUT)?;

    assert_eq!(response["id"], "raw-1");
    assert_eq!(response["result"], json!({ "raw": true }));
    Ok(())
}

fn host_notification_timeout_resets_generation_but_raw_timeout_does_not() -> Result<()> {
    let host = ProcessHost::new(mock_spec("newline")?, NewlineJsonFraming::default());
    let pid = host.request("pid", json!({}), SHORT_TIMEOUT)?;
    let timeout = Duration::from_millis(20);

    let error = host.recv_frame(timeout).unwrap_err();
    assert!(matches!(
        error.downcast_ref::<ReceiveFrameError>(),
        Some(ReceiveFrameError::Timeout { .. })
    ));
    assert_eq!(host.request("pid", json!({}), SHORT_TIMEOUT)?, pid);

    host.wait_notification("mock/absent", timeout).unwrap_err();
    assert_ne!(host.request("pid", json!({}), SHORT_TIMEOUT)?, pid);
    Ok(())
}

fn raw_timeout_does_not_terminate_child() -> Result<()> {
    let spec = mock_spec("newline")?;
    let mut session = ProcessSession::spawn(&spec, NewlineJsonFraming::default())?;

    let error = session
        .recv_frame(Duration::from_millis(20))
        .expect_err("raw receive should time out while the child stays idle");
    assert!(
        matches!(error, ReceiveFrameError::Timeout { .. }),
        "unexpected raw receive error: {error}"
    );

    session.send_frame(json!({
        "jsonrpc": "2.0",
        "id": "after-timeout",
        "method": "echo",
        "params": { "alive": true }
    }))?;
    let response = session.recv_frame(SHORT_TIMEOUT)?;
    assert_eq!(response["result"], json!({ "alive": true }));
    Ok(())
}

fn duplex_transport_serializes_concurrent_frames() -> Result<()> {
    const WRITERS: usize = 32;

    let spec = mock_spec("newline")?;
    let mut transport = ProcessTransport::spawn(&spec, NewlineJsonFraming::default())?;
    let barrier = Arc::new(Barrier::new(WRITERS + 1));
    let mut writers = Vec::new();
    for id in 0..WRITERS {
        let writer = transport.frame_writer();
        let barrier = Arc::clone(&barrier);
        writers.push(thread::spawn(move || {
            barrier.wait();
            writer.send_frame(json!({
                "jsonrpc": "2.0",
                "id": format!("concurrent-{id}"),
                "method": "echo",
                "params": { "writer": id }
            }))
        }));
    }

    barrier.wait();
    for writer in writers {
        writer
            .join()
            .map_err(|_| anyhow!("concurrent writer thread panicked"))??;
    }

    let mut observed = BTreeSet::new();
    for _ in 0..WRITERS {
        let response = transport.recv_frame(SHORT_TIMEOUT)?;
        let id = response["id"]
            .as_str()
            .ok_or_else(|| anyhow!("concurrent response id is not a string"))?;
        let writer = response["result"]["writer"]
            .as_u64()
            .ok_or_else(|| anyhow!("concurrent response is missing writer id"))?;
        assert_eq!(id, format!("concurrent-{writer}"));
        observed.insert(writer);
    }
    assert_eq!(observed.len(), WRITERS);
    Ok(())
}

fn shutdown_does_not_mark_unclaimed_writes_started() -> Result<()> {
    use proteus_process_host::ProcessFrameLane;

    let spec = mock_spec("newline")?;
    let mut transport = ProcessTransport::spawn(&spec, NewlineJsonFraming::default())?;
    let writer = transport.frame_writer();
    writer.send_frame(request(
        "pause",
        "pause_then_echo",
        json!({"delay_ms": 3000}),
    ))?;
    let active = writer.queue_frame(request(
        "in-progress",
        "echo",
        json!({"payload": "x".repeat(2 * 1024 * 1024)}),
    ))?;
    wait_for_dispatch_start(&active)?;
    let data = writer.queue_frame(request("queued-data", "echo", json!({})))?;
    let control = writer.queue_control_frame(request("queued-control", "echo", json!({})))?;
    assert!(
        !data.is_started() && !control.is_started(),
        "fixture did not block the writer"
    );
    assert!(writer.byte_usage(ProcessFrameLane::Control).0 > 0);

    transport.terminate()?;
    assert!(active.is_started());
    assert_eq!(writer.byte_usage(ProcessFrameLane::Data).0, 0);
    assert_eq!(writer.byte_usage(ProcessFrameLane::Control).0, 0);
    for dispatch in [data, control] {
        assert!(
            !dispatch.is_started(),
            "writer shutdown must not mark a discarded queued frame started"
        );
        assert!(!dispatch.is_written());
        assert!(!dispatch.cancel_before_write());
        assert!(matches!(
            dispatch.wait(),
            Err(SendFrameError::WriterStopped { .. })
        ));
    }
    Ok(())
}

fn control_frames_overtake_queued_data() -> Result<()> {
    let spec = mock_spec("newline")?;
    let limits = ProcessTransportLimits::new(ReceiveLimits::default(), 4).with_control_queue(2);
    let mut transport =
        ProcessTransport::spawn_with_limits(&spec, NewlineJsonFraming::default(), limits)?;
    let writer = transport.frame_writer();
    writer.send_frame(request("pause", "pause_then_echo", json!({"delay_ms":150})))?;
    thread::sleep(Duration::from_millis(20));

    let first = writer.queue_frame(request(
        "data-first",
        "echo",
        json!({"payload":"x".repeat(2 * 1024 * 1024)}),
    ))?;
    wait_for_dispatch_start(&first)?;
    let second = writer.queue_frame(request("data-second", "echo", json!({})))?;
    let control = writer.queue_control_frame(request("control", "echo", json!({})))?;

    assert_eq!(transport.recv_frame(Duration::from_secs(2))?["id"], "pause");
    assert_eq!(
        transport.recv_frame(Duration::from_secs(2))?["id"],
        "data-first"
    );
    assert_eq!(
        transport.recv_frame(Duration::from_secs(2))?["id"],
        "control"
    );
    assert_eq!(
        transport.recv_frame(Duration::from_secs(2))?["id"],
        "data-second"
    );
    first.wait()?;
    control.wait()?;
    second.wait()?;
    Ok(())
}

fn queued_data_can_be_canceled_before_write() -> Result<()> {
    let spec = mock_spec("newline")?;
    let limits = ProcessTransportLimits::new(ReceiveLimits::default(), 4).with_control_queue(2);
    let mut transport =
        ProcessTransport::spawn_with_limits(&spec, NewlineJsonFraming::default(), limits)?;
    let writer = transport.frame_writer();
    writer.send_frame(request(
        "pause-cancel",
        "pause_then_echo",
        json!({"delay_ms":150}),
    ))?;
    thread::sleep(Duration::from_millis(20));

    let blocker = writer.queue_frame(request(
        "blocker",
        "echo",
        json!({"payload":"x".repeat(2 * 1024 * 1024)}),
    ))?;
    wait_for_dispatch_start(&blocker)?;
    let canceled = writer.queue_frame(request("canceled", "echo", json!({})))?;
    assert!(canceled.cancel_before_write());
    let control = writer.queue_control_frame(request("after-cancel", "echo", json!({})))?;

    assert_eq!(
        transport.recv_frame(Duration::from_secs(2))?["id"],
        "pause-cancel"
    );
    assert_eq!(
        transport.recv_frame(Duration::from_secs(2))?["id"],
        "blocker"
    );
    assert_eq!(
        transport.recv_frame(Duration::from_secs(2))?["id"],
        "after-cancel"
    );
    assert!(matches!(
        canceled.wait(),
        Err(SendFrameError::CanceledBeforeWrite)
    ));
    blocker.wait()?;
    control.wait()?;
    assert!(matches!(
        transport.recv_frame(Duration::from_millis(30)),
        Err(ReceiveFrameError::Timeout { .. })
    ));
    Ok(())
}

fn writer_frame_and_byte_limits_are_enforced() -> Result<()> {
    let spec = mock_spec("newline")?;
    let limits = ProcessTransportLimits::new(ReceiveLimits::default(), 4)
        .with_control_queue(2)
        .with_write_byte_limits(3 * 1024 * 1024, 2500 * 1024, 1024 * 1024);
    let mut transport =
        ProcessTransport::spawn_with_limits(&spec, NewlineJsonFraming::default(), limits)?;
    let writer = transport.frame_writer();
    writer.send_frame(request(
        "pause-bounds",
        "pause_then_echo",
        json!({"delay_ms":150}),
    ))?;
    thread::sleep(Duration::from_millis(20));
    let blocker = writer.queue_frame(request(
        "bounded-blocker",
        "echo",
        json!({"payload":"x".repeat(2 * 1024 * 1024)}),
    ))?;
    wait_for_dispatch_start(&blocker)?;

    let bytes_error = writer
        .queue_frame(request(
            "byte-overflow",
            "echo",
            json!({"payload":"x".repeat(1024 * 1024)}),
        ))
        .expect_err("aggregate data writer byte budget must be enforced");
    assert!(matches!(bytes_error, SendFrameError::QueueBytesFull { .. }));
    let frame_error = writer
        .queue_control_frame(request(
            "frame-overflow",
            "echo",
            json!({"payload":"x".repeat(4 * 1024 * 1024)}),
        ))
        .expect_err("per-frame writer limit must be enforced");
    assert!(matches!(frame_error, SendFrameError::FrameTooLarge { .. }));
    transport.terminate()?;
    let _ = blocker.wait();
    Ok(())
}

fn writer_exact_lengths_cover_escaping_and_error_precedence() -> Result<()> {
    let frame = request(
        "exact-size",
        "echo",
        json!({
            "\0\n\"\\🦀": [null, true, false, -0.0, u64::MAX, "\u{2028}\u{2029}"],
            "controls": (0u8..=31).map(char::from).collect::<String>(),
        }),
    );
    let bytes = serde_json::to_vec(&frame)?.len();
    let spec = mock_spec("newline")?;
    let limits = ProcessTransportLimits::new(ReceiveLimits::default(), 4)
        .with_control_queue(2)
        .with_write_byte_limits(bytes, bytes, bytes);
    let mut exact =
        ProcessTransport::spawn_with_limits(&spec, NewlineJsonFraming::default(), limits)?;
    let writer = exact.frame_writer();
    writer.send_frame(frame.clone())?;
    assert_eq!(exact.recv_frame(SHORT_TIMEOUT)?["result"], frame["params"]);
    writer.send_control_frame(frame.clone())?;
    assert_eq!(exact.recv_frame(SHORT_TIMEOUT)?["result"], frame["params"]);
    exact.terminate()?;

    // FrameTooLarge still wins even when the whole frame also exceeds the
    // lane byte budget. Admission must not stop at the first escape fragment.
    for (max_frame, max_queue, frame_error) in [(bytes - 1, 1, true), (bytes, bytes - 1, false)] {
        let limits = ProcessTransportLimits::new(ReceiveLimits::default(), 4)
            .with_control_queue(2)
            .with_write_byte_limits(max_frame, max_queue, max_queue);
        let mut transport =
            ProcessTransport::spawn_with_limits(&spec, NewlineJsonFraming::default(), limits)?;
        let writer = transport.frame_writer();
        for error in [
            writer.queue_frame(frame.clone()).unwrap_err(),
            writer.queue_control_frame(frame.clone()).unwrap_err(),
        ] {
            if frame_error {
                assert_eq!(
                    error,
                    SendFrameError::FrameTooLarge {
                        bytes,
                        max_frame_bytes: max_frame
                    }
                );
            } else {
                assert!(matches!(error, SendFrameError::QueueBytesFull {
                    attempted_bytes,
                    max_queued_bytes,
                    ..
                } if attempted_bytes == bytes && max_queued_bytes == max_queue));
            }
        }
        transport.terminate()?;
    }
    Ok(())
}

fn completed_frames_release_credit_before_following_admission() -> Result<()> {
    use proteus_process_host::ProcessFrameLane;

    let frame = request(
        "credit-0",
        "echo",
        json!({"text": "пример🦀\n".repeat(128)}),
    );
    let bytes = serde_json::to_vec(&frame)?.len();
    let limits = ProcessTransportLimits::new(ReceiveLimits::default(), 4)
        .with_write_byte_limits(bytes, bytes, bytes);
    let spec = mock_spec("newline")?;
    let mut transport =
        ProcessTransport::spawn_with_limits(&spec, NewlineJsonFraming::default(), limits)?;
    let writer = transport.frame_writer();
    for lane in [ProcessFrameLane::Data, ProcessFrameLane::Control] {
        for index in 0..4 {
            let mut request = frame.clone();
            request["id"] = json!(format!("credit-{index}"));
            let dispatch = match lane {
                ProcessFrameLane::Data => writer.queue_frame(request)?,
                ProcessFrameLane::Control => writer.queue_control_frame(request)?,
            };
            dispatch.wait()?;
            assert_eq!(writer.byte_usage(lane).0, 0);
        }
        for index in 0..4 {
            let response = transport.recv_frame(SHORT_TIMEOUT)?;
            assert_eq!(response["id"], format!("credit-{index}"));
            assert_eq!(response["result"], frame["params"]);
        }
    }
    Ok(())
}

fn request(id: &str, method: &str, params: Value) -> Value {
    let mut frame = json!({"jsonrpc":"2.0", "id":id, "method":method, "params":null});
    frame["params"] = params;
    frame
}

fn wait_for_dispatch_start(dispatch: &proteus_process_host::FrameDispatch) -> Result<()> {
    for _ in 0..200 {
        if dispatch.is_started() {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(1));
    }
    Err(anyhow!("queued frame never reached the writer"))
}

fn slow_transport_consumer_remains_receive_bounded() -> Result<()> {
    let spec = mock_spec("newline")?;
    let limits = ProcessTransportLimits::new(ReceiveLimits::new(2, 1024 * 1024), 8);
    let mut transport =
        ProcessTransport::spawn_with_limits(&spec, NewlineJsonFraming::default(), limits)?;

    transport.send_frame(json!({
        "jsonrpc": "2.0",
        "id": "slow-consumer",
        "method": "three_notifications_then_echo",
        "params": {}
    }))?;
    thread::sleep(Duration::from_millis(30));

    for order in 1..=2 {
        let frame = transport.recv_frame(SHORT_TIMEOUT)?;
        assert_eq!(frame["method"], "mock/burst");
        assert_eq!(frame["params"]["order"], order);
    }
    let error = transport
        .recv_frame(SHORT_TIMEOUT)
        .expect_err("a slow consumer must trip the bounded frame queue");
    assert!(
        error
            .to_string()
            .contains("receive buffer exceeded frame count limit: attempted 3, max 2"),
        "unexpected slow-consumer error: {error}"
    );
    Ok(())
}

fn receive_backpressure_delivers_the_entire_burst_in_order() -> Result<()> {
    let spec = mock_spec("newline")?;
    let sample = json!({
        "jsonrpc": "2.0",
        "method": "mock/burst",
        "params": {"order": 1}
    });
    let frame_bytes = serde_json::to_vec(&sample)?.len();
    // Each mode holds one notification at a time, hitting either count or bytes.
    for receive in [
        ReceiveLimits::new(1, 1024),
        ReceiveLimits::new(8, frame_bytes),
    ] {
        let limits = ProcessTransportLimits::new(receive, 8).with_receive_backpressure();
        let mut transport =
            ProcessTransport::spawn_with_limits(&spec, NewlineJsonFraming::default(), limits)?;
        transport.send_frame(request(
            "burst",
            "three_notifications_then_echo",
            json!({"answer":42}),
        ))?;
        thread::sleep(Duration::from_millis(30));
        for order in 1..=3 {
            let frame = transport.recv_frame(SHORT_TIMEOUT)?;
            assert_eq!(frame["method"], "mock/burst");
            assert_eq!(frame["params"]["order"], order);
        }
        let response = transport.recv_frame(SHORT_TIMEOUT)?;
        assert_eq!(response["id"], "burst");
        assert_eq!(response["result"], json!({"answer":42}));
    }
    Ok(())
}

fn terminate_wakes_reader_and_exit_waiters() -> Result<()> {
    let spec = mock_spec("newline")?;
    let mut transport = ProcessTransport::spawn(&spec, NewlineJsonFraming::default())?;
    let lifecycle = transport.lifecycle();
    let barrier = Arc::new(Barrier::new(4));

    let reader_barrier = Arc::clone(&barrier);
    let reader = thread::spawn(move || {
        reader_barrier.wait();
        let started = Instant::now();
        let result = transport.recv_frame(Duration::from_secs(5));
        (result, started.elapsed())
    });

    let mut waiters = Vec::new();
    for _ in 0..2 {
        let waiter_lifecycle = lifecycle.clone();
        let waiter_barrier = Arc::clone(&barrier);
        waiters.push(thread::spawn(move || {
            waiter_barrier.wait();
            waiter_lifecycle.wait_for_exit(Duration::from_secs(5))
        }));
    }

    barrier.wait();
    thread::sleep(Duration::from_millis(20));
    let first_exit = lifecycle.terminate()?;
    let second_exit = lifecycle.terminate()?;
    assert_eq!(first_exit, second_exit, "terminate must be idempotent");

    let (reader_result, elapsed) = reader
        .join()
        .map_err(|_| anyhow!("transport reader thread panicked"))?;
    assert!(
        matches!(reader_result, Err(ReceiveFrameError::ReaderStopped { .. })),
        "terminate must wake the frame reader: {reader_result:?}"
    );
    assert!(
        elapsed < Duration::from_secs(1),
        "reader waited for its original timeout: {elapsed:?}"
    );
    for waiter in waiters {
        assert_eq!(
            waiter
                .join()
                .map_err(|_| anyhow!("lifecycle waiter thread panicked"))??,
            Some(first_exit.clone())
        );
    }
    Ok(())
}

#[cfg(unix)]
fn terminate_kills_descendants_holding_stdio() -> Result<()> {
    let spec = ProcessSpec::new("sh").args([
        "-c",
        r#"sh -c 'printf "{\"descendant\":%s}\n" "$$"; exec sleep 5' & wait"#,
    ]);
    let mut transport = ProcessTransport::spawn(&spec, NewlineJsonFraming::default())?;
    // The descendant itself writes on the inherited pipe. The parent shell
    // may not even have started it when a fixed delay expires.
    let ready = transport.recv_frame(Duration::from_secs(2))?;
    let descendant = ready["descendant"]
        .as_u64()
        .and_then(|pid| u32::try_from(pid).ok())
        .filter(|&pid| pid != 0)
        .ok_or_else(|| anyhow!("invalid descendant readiness frame: {ready}"))?;
    assert_ne!(transport.pid(), descendant, "expected a distinct child");
    let started = Instant::now();

    transport.terminate()?;

    assert!(
        started.elapsed() < Duration::from_secs(1),
        "process-group termination waited for descendant-held stdio: {:?}",
        started.elapsed()
    );
    #[cfg(target_os = "linux")]
    assert_process_not_running(descendant)?;
    Ok(())
}

#[cfg(target_os = "linux")]
fn natural_exit_cleans_descendants_before_reaping() -> Result<()> {
    let spec = ProcessSpec::new("sh").args([
        "-c",
        "sleep 5 & printf '{\"descendant\":%s}\n' \"$!\"; read release; exit 0",
    ]);
    let mut transport = ProcessTransport::spawn(&spec, NewlineJsonFraming::default())?;
    let frame = transport.recv_frame(SHORT_TIMEOUT)?;
    let descendant = frame["descendant"].as_u64().expect("descendant pid") as u32;
    let lifecycle = transport.lifecycle();
    transport.send_frame(json!("release"))?;
    assert!(lifecycle.wait_for_exit(SHORT_TIMEOUT)?.is_some());
    let started = Instant::now();
    transport.terminate()?;
    assert!(started.elapsed() < Duration::from_secs(1));
    assert_process_not_running(descendant)?;
    // Published exit means that cleanup already happened. Repeated calls only
    // return that status; they cannot signal a potentially reused numeric pid.
    assert_eq!(lifecycle.terminate()?, lifecycle.terminate()?);
    Ok(())
}

#[cfg(target_os = "linux")]
fn lazy_restart_after_natural_exit_with_descendant_pipes() -> Result<()> {
    let host = ProcessHost::new(mock_spec("newline")?, NewlineJsonFraming::default());
    let mut session = host.ensure_session()?;
    let old_pid = session.pid();
    let descendant = session
        .request("spawn_descendant", json!({}), SHORT_TIMEOUT)?
        .as_u64()
        .expect("descendant pid") as u32;
    let lifecycle = session.lifecycle();
    session.notify("exit", json!({}))?;
    drop(session);
    assert!(lifecycle.wait_for_exit(SHORT_TIMEOUT)?.is_some());

    let started = Instant::now();
    let new_pid = host.request("pid", json!({}), SHORT_TIMEOUT)?;
    assert_ne!(new_pid, json!(old_pid));
    assert!(started.elapsed() < Duration::from_secs(1));
    assert_process_not_running(descendant)?;
    Ok(())
}

#[cfg(target_os = "linux")]
fn assert_process_not_running(pid: u32) -> Result<()> {
    let deadline = Instant::now() + SHORT_TIMEOUT;
    loop {
        match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Ok(stat)
                if stat
                    .rsplit_once(") ")
                    .is_some_and(|(_, fields)| fields.starts_with('Z')) =>
            {
                // Orphans may await their init process's reap, but no longer
                // own pipes or execute code after group termination.
                return Ok(());
            }
            result if Instant::now() >= deadline => {
                return Err(anyhow!("descendant {pid} still running: {result:?}"));
            }
            _ => thread::sleep(Duration::from_millis(5)),
        }
    }
}

fn host_terminate_interrupts_blocked_request() -> Result<()> {
    let spec = mock_spec("newline")?;
    let host = Arc::new(ProcessHost::new(spec, NewlineJsonFraming::default()));
    let request_host = Arc::clone(&host);
    let request = thread::spawn(move || {
        let started = Instant::now();
        let result = request_host.request("never_respond", json!({}), Duration::from_secs(5));
        (result, started.elapsed())
    });

    thread::sleep(Duration::from_millis(30));
    host.terminate()?;
    let (result, elapsed) = request
        .join()
        .map_err(|_| anyhow!("blocked host request thread panicked"))?;
    assert!(result.is_err(), "terminated request unexpectedly succeeded");
    assert!(
        elapsed < Duration::from_secs(1),
        "host terminate waited for the request timeout: {elapsed:?}"
    );

    let response = host.request("echo", json!({ "restarted": true }), SHORT_TIMEOUT)?;
    assert_eq!(response, json!({ "restarted": true }));
    Ok(())
}

#[derive(Clone)]
struct ObserveQueuedReplies<F> {
    framing: F,
    reads: Arc<AtomicUsize>,
    decoded_third: std::sync::mpsc::Sender<()>,
}

impl<F: Framing> Framing for ObserveQueuedReplies<F> {
    fn write_frame<W: Write>(&self, writer: &mut W, message: &Value) -> Result<()> {
        self.framing.write_frame(writer, message)
    }

    fn read_frame<R: io::BufRead>(&self, reader: &mut R) -> Result<Value> {
        let value = self.framing.read_frame(reader)?;
        if self.reads.fetch_add(1, Ordering::Relaxed) == 2 {
            // The stdout worker publishes each decoded frame before reading
            // another. At this point the first two responses are queued.
            self.decoded_third.send(())?;
        }
        Ok(value)
    }
}

fn drain_exited_generation<F: Framing>(mode: &str, framing: F) -> Result<()> {
    let (decoded_tx, decoded_rx) = std::sync::mpsc::channel();
    let initializations = Arc::new(AtomicUsize::new(0));
    let observed_starts = Arc::clone(&initializations);
    let host = ProcessHost::with_initializer(
        mock_spec(mode)?,
        ObserveQueuedReplies {
            framing,
            reads: Arc::new(AtomicUsize::new(0)),
            decoded_third: decoded_tx,
        },
        move |_| {
            observed_starts.fetch_add(1, Ordering::Relaxed);
            Ok(())
        },
    );
    let lifecycle = host.ensure_session()?.lifecycle();
    for order in 1..=3 {
        host.send_frame(request(&format!("reply-{order}"), "echo", json!(order)))?;
    }
    decoded_rx.recv_timeout(Duration::from_secs(1))?;
    host.ensure_session()?.frame_writer().queue_frame(json!({
        "jsonrpc": "2.0", "method": "exit", "params": {}
    }))?;
    let ended = lifecycle
        .wait_for_exit(Duration::from_secs(1))?
        .ok_or_else(|| anyhow!("producer did not exit"))?;
    assert!(ended.success());

    let blocking_first = mode == "content-length";
    let first = if blocking_first {
        host.recv_frame(Duration::from_millis(50)).ok()
    } else {
        host.try_recv_frame()?
    };
    anyhow::ensure!(
        first.as_ref().is_some_and(|frame| frame["id"] == "reply-1"),
        "raw receive replaced the exited generation before reading its queued response"
    );
    assert_eq!(first.unwrap()["result"], 1);
    let second = if blocking_first {
        host.try_recv_frame()?.expect("second queued response")
    } else {
        host.recv_frame(SHORT_TIMEOUT)?
    };
    assert_eq!(second["id"], "reply-2");
    assert_eq!(second["result"], 2);
    let stop = match host.recv_frame(SHORT_TIMEOUT) {
        Ok(last) => {
            assert_eq!(last["id"], "reply-3");
            host.recv_frame(SHORT_TIMEOUT).unwrap_err()
        }
        Err(stop) => stop,
    };
    assert!(matches!(
        stop.downcast_ref(),
        Some(ReceiveFrameError::ReaderStopped { .. })
    ));
    assert_eq!(initializations.load(Ordering::Relaxed), 1);
    assert_eq!(host.request("echo", json!(42), SHORT_TIMEOUT)?, json!(42));
    assert_eq!(initializations.load(Ordering::Relaxed), 2);
    assert!(
        !host
            .ensure_session()?
            .lifecycle()
            .same_generation(&lifecycle)
    );
    Ok(())
}

fn raw_receive_drains_exited_newline_generation() -> Result<()> {
    drain_exited_generation("newline", NewlineJsonFraming::default())
}

fn raw_receive_drains_exited_content_length_generation() -> Result<()> {
    drain_exited_generation("content-length", ContentLengthFraming::default())
}

fn notifications_buffered_during_request_and_drained() -> Result<()> {
    let spec = mock_spec("newline")?;
    let mut session = ProcessSession::spawn(&spec, NewlineJsonFraming::default())?;

    let response = session.request("notify_then_echo", json!({ "ok": true }), SHORT_TIMEOUT)?;
    let notifications = session.drain_notifications();

    assert_eq!(response, json!({ "ok": true }));
    assert_eq!(notifications.len(), 1);
    assert_eq!(notifications[0]["method"], "mock/during_request");
    Ok(())
}

fn wait_notification_receives_requested_method() -> Result<()> {
    let spec = mock_spec("newline")?;
    let mut session = ProcessSession::spawn(&spec, NewlineJsonFraming::default())?;

    session.notify("send_notifications", json!({}))?;
    let notification = session.wait_notification("mock/target", SHORT_TIMEOUT)?;
    let buffered = session.drain_notifications();

    assert_eq!(notification["method"], "mock/target");
    assert_eq!(buffered.len(), 1);
    assert_eq!(buffered[0]["method"], "mock/other");
    Ok(())
}

#[derive(Clone)]
struct GatedStdoutFrame {
    decoded: std::sync::mpsc::Sender<()>,
    publish: Arc<std::sync::Mutex<Option<std::sync::mpsc::Receiver<()>>>>,
}

impl Framing for GatedStdoutFrame {
    fn write_frame<W: Write>(&self, writer: &mut W, value: &Value) -> Result<()> {
        NewlineJsonFraming::default().write_frame(writer, value)
    }

    fn read_frame<R: io::BufRead>(&self, reader: &mut R) -> Result<Value> {
        let value = NewlineJsonFraming::default().read_frame(reader)?;
        let publish = self.publish.lock().unwrap().take();
        if let Some(publish) = publish {
            self.decoded.send(())?;
            publish.recv_timeout(Duration::from_secs(2))?;
        }
        Ok(value)
    }
}

fn one_shot_final_frame(expect_success: bool) -> Result<()> {
    let spec = mock_spec("newline")?;
    let (decoded_tx, decoded_rx) = std::sync::mpsc::channel();
    let (publish_tx, publish_rx) = std::sync::mpsc::channel();
    let mut transport = ProcessTransport::spawn(
        &spec,
        GatedStdoutFrame {
            decoded: decoded_tx,
            publish: Arc::new(std::sync::Mutex::new(Some(publish_rx))),
        },
    )?;
    let output = json!({"success": expect_success, "body": "final response"});
    transport.send_frame(request("final", "echo_then_exit", output.clone()))?;
    decoded_rx.recv_timeout(Duration::from_secs(1))?;
    let exit = transport
        .lifecycle()
        .wait_for_exit(Duration::from_secs(1))?
        .ok_or_else(|| anyhow!("one-shot child did not exit"))?;
    // The child really exited and the complete frame has been decoded, but the
    // stdout thread has not handed it to the bounded queue yet.
    let try_early = transport.try_recv_frame();
    let read_early = transport.recv_frame(Duration::ZERO);
    publish_tx.send(())?;
    assert_eq!(exit.success(), expect_success);
    if expect_success {
        assert_eq!(try_early, Ok(None));
        assert_eq!(
            read_early,
            Err(ReceiveFrameError::Timeout {
                timeout: Duration::ZERO
            })
        );
        let frame = transport.recv_frame(SHORT_TIMEOUT)?;
        assert_eq!(frame["id"], "final");
        assert_eq!(frame["result"], output);
        assert!(matches!(
            transport.recv_frame(SHORT_TIMEOUT),
            Err(ReceiveFrameError::ReaderStopped { .. })
        ));
    } else {
        let reason = format!("child process {} exited with code 2", transport.pid());
        assert_eq!(
            try_early,
            Err(ReceiveFrameError::ReaderStopped {
                reason: reason.clone()
            })
        );
        assert_eq!(read_early, Err(ReceiveFrameError::ReaderStopped { reason }));
    }
    Ok(())
}

#[cfg(unix)]
fn clean_exit_leaves_the_last_stdout_frame_readable() -> Result<()> {
    one_shot_final_frame(true)
}

fn abnormal_exit_still_stops_a_pending_read() -> Result<()> {
    one_shot_final_frame(false)
}

fn timeout_kills_child_and_returns_error() -> Result<()> {
    let spec = mock_spec("newline")?;
    let mut session = ProcessSession::spawn(&spec, NewlineJsonFraming::default())?;

    let error = session
        .request("never_respond", json!({}), Duration::from_millis(50))
        .expect_err("request should time out");

    assert!(error.to_string().contains("within 50ms"));
    Ok(())
}

fn lazy_restart_after_child_exit() -> Result<()> {
    let spec = mock_spec("newline")?;
    let host = ProcessHost::new(spec, NewlineJsonFraming::default());

    let error = host
        .request("exit", json!({}), SHORT_TIMEOUT)
        .expect_err("first request should fail when child exits");
    assert!(
        error.to_string().contains("closed")
            || error.to_string().contains("stopped")
            // The lifecycle notification can now arrive before pipe EOF.
            || error.to_string().contains("exited successfully with code 0"),
        "unexpected error: {error}"
    );

    let response = host.request("echo", json!({ "after": "restart" }), SHORT_TIMEOUT)?;
    assert_eq!(response, json!({ "after": "restart" }));
    Ok(())
}

fn host_restarts_the_exact_failed_rpc_session() -> Result<()> {
    let host = ProcessHost::new(
        mock_spec("content-length")?,
        ContentLengthFraming::default(),
    );
    let old = host.ensure_session()?.lifecycle();
    let error = host
        .request("application_error", Value::Null, SHORT_TIMEOUT)
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("fixture workspace temporarily unavailable")
    );
    let fresh = host.ensure_session()?.lifecycle();
    assert!(!fresh.same_generation(&old));
    assert_eq!(host.request("echo", json!(42), SHORT_TIMEOUT)?, json!(42));
    Ok(())
}

fn explicit_terminate_and_reset_restart_child() -> Result<()> {
    let spec = mock_spec("newline")?;
    let host = ProcessHost::new(spec, NewlineJsonFraming::default());

    let first_pid = host.request("pid", json!({}), SHORT_TIMEOUT)?;
    host.terminate()?;
    let second_pid = host.request("pid", json!({}), SHORT_TIMEOUT)?;
    assert_ne!(first_pid, second_pid, "terminate must discard the child");

    host.reset();
    let third_pid = host.request("pid", json!({}), SHORT_TIMEOUT)?;
    assert_ne!(second_pid, third_pid, "reset must discard the child");
    Ok(())
}

fn initializer_runs_once_per_generation() -> Result<()> {
    const CALLERS: usize = 8;

    let spec = mock_spec("newline")?;
    let initialized = Arc::new(AtomicUsize::new(0));
    let initializer_count = Arc::clone(&initialized);
    let host = Arc::new(ProcessHost::with_initializer(
        spec,
        NewlineJsonFraming::default(),
        move |session| {
            initializer_count.fetch_add(1, Ordering::SeqCst);
            session
                .request("echo", json!({ "initialize": true }), SHORT_TIMEOUT)
                .map(|_| ())
        },
    ));

    let barrier = Arc::new(Barrier::new(CALLERS + 1));
    let mut callers = Vec::new();
    for id in 0..CALLERS {
        let host = Arc::clone(&host);
        let barrier = Arc::clone(&barrier);
        callers.push(thread::spawn(move || {
            barrier.wait();
            host.request("echo", json!({ "caller": id }), SHORT_TIMEOUT)
        }));
    }
    barrier.wait();
    for caller in callers {
        caller
            .join()
            .map_err(|_| anyhow!("process host caller thread panicked"))??;
    }
    assert_eq!(initialized.load(Ordering::SeqCst), 1);

    host.terminate()?;
    host.request("echo", json!({ "generation": 2 }), SHORT_TIMEOUT)?;
    assert_eq!(initialized.load(Ordering::SeqCst), 2);
    Ok(())
}

fn receive_frame_count_bounds_notification_backlog() -> Result<()> {
    let spec = mock_spec("newline")?;
    let limits = ReceiveLimits::new(2, 1024 * 1024);
    let mut session =
        ProcessSession::spawn_with_receive_limits(&spec, NewlineJsonFraming::default(), limits)?;

    let error = session
        .request("three_notifications_then_echo", json!({}), SHORT_TIMEOUT)
        .expect_err("third retained notification must exceed the frame budget");

    assert!(
        error
            .to_string()
            .contains("receive buffer exceeded frame count limit"),
        "unexpected count-limit error: {error}"
    );
    assert_eq!(session.drain_notifications().len(), 2);
    Ok(())
}

fn receive_aggregate_bytes_bound_notification_backlog() -> Result<()> {
    let spec = mock_spec("newline")?;
    let first_bytes = serde_json::to_vec(&large_notification(1))?.len();
    let second_bytes = serde_json::to_vec(&large_notification(2))?.len();
    let limits = ReceiveLimits::new(8, first_bytes + second_bytes - 1);
    let mut session =
        ProcessSession::spawn_with_receive_limits(&spec, NewlineJsonFraming::default(), limits)?;

    let error = session
        .request("large_notifications_then_echo", json!({}), SHORT_TIMEOUT)
        .expect_err("second retained notification must exceed aggregate bytes");

    assert!(
        error
            .to_string()
            .contains("receive buffer exceeded aggregate byte limit"),
        "unexpected aggregate-limit error: {error}"
    );
    assert_eq!(session.drain_notifications().len(), 1);
    Ok(())
}

fn wait_notification_skips_same_method_worker_requests() -> Result<()> {
    let mut session = ProcessSession::spawn(&mock_spec("newline")?, NewlineJsonFraming::default())?;
    session.notify(
        "send_notifications",
        json!({"include_worker_request": true}),
    )?;
    let notification = session.wait_notification("mock/target", SHORT_TIMEOUT)?;
    assert!(
        notification.get("id").is_none(),
        "received a request, not a notification"
    );
    assert_eq!(notification["params"]["order"], 2);
    let queued = session.drain_notifications();
    assert_eq!(queued.len(), 1);
    assert_eq!(queued[0]["method"], "mock/other");
    assert_eq!(
        session.request("echo", json!(42), SHORT_TIMEOUT)?,
        json!(42)
    );
    Ok(())
}

fn invalid_receive_limits_fail_before_spawn() -> Result<()> {
    let spec = ProcessSpec::new("this-command-must-not-be-spawned");
    let error = ProcessSession::spawn_with_receive_limits(
        &spec,
        NewlineJsonFraming::default(),
        ReceiveLimits::new(0, 1024),
    )
    .expect_err("zero frame budget must fail before command spawn");

    assert!(
        error
            .to_string()
            .contains("max_buffered_frames must be greater than zero"),
        "unexpected receive-limit validation error: {error}"
    );

    let error = ProcessTransport::spawn_with_limits(
        &spec,
        NewlineJsonFraming::default(),
        ProcessTransportLimits::new(ReceiveLimits::default(), 0),
    )
    .expect_err("zero writer queue must fail before command spawn");
    assert!(
        error
            .to_string()
            .contains("max_queued_writes must be greater than zero"),
        "unexpected writer-limit validation error: {error}"
    );

    let error = ProcessTransport::spawn_with_limits(
        &spec,
        NewlineJsonFraming::default(),
        ProcessTransportLimits::default().with_control_queue(0),
    )
    .expect_err("zero control writer queue must fail before command spawn");
    assert!(
        error
            .to_string()
            .contains("max_queued_control_writes must be greater than zero"),
        "unexpected control-writer validation error: {error}"
    );

    let error = ProcessTransport::spawn_with_limits(
        &spec,
        NewlineJsonFraming::default(),
        ProcessTransportLimits::default().with_write_byte_limits(0, 1, 1),
    )
    .expect_err("zero outbound frame budget must fail before command spawn");
    assert!(
        error
            .to_string()
            .contains("max_frame_bytes must be greater than zero"),
        "unexpected writer-byte validation error: {error}"
    );
    Ok(())
}

fn process_spec_clears_unlisted_environment() -> Result<()> {
    let (blocked_name, _) = unlisted_parent_environment()?;
    let parent_path = env::var("PATH")?;
    let spec = mock_spec("newline")?.env("PROCESS_HOST_SCOPED", "scoped-value");
    let mut session = ProcessSession::spawn(&spec, NewlineJsonFraming::default())?;

    let values = inspect_environment(
        &mut session,
        &["PATH", blocked_name.as_str(), "PROCESS_HOST_SCOPED"],
    )?;

    assert_eq!(values["PATH"], parent_path);
    assert_eq!(values[&blocked_name], Value::Null);
    assert_eq!(values["PROCESS_HOST_SCOPED"], "scoped-value");
    Ok(())
}

fn process_spec_allowlists_parent_environment() -> Result<()> {
    let (name, parent_value) = unlisted_parent_environment()?;
    let spec = mock_spec("newline")?.env_allowlist([name.clone()]);
    let mut session = ProcessSession::spawn(&spec, NewlineJsonFraming::default())?;

    let values = inspect_environment(&mut session, &[name.as_str()])?;

    assert_eq!(values[&name], parent_value);

    let spec = mock_spec("newline")?
        .env_allowlist([name.clone()])
        .env(name.clone(), "explicit-override");
    let mut session = ProcessSession::spawn(&spec, NewlineJsonFraming::default())?;
    let values = inspect_environment(&mut session, &[name.as_str()])?;
    assert_eq!(values[&name], "explicit-override");
    Ok(())
}

fn process_spec_rejects_invalid_environment() -> Result<()> {
    let spec = ProcessSpec::new("this-command-must-not-be-spawned").env_allowlist(["INVALID=ENV"]);
    let error = ProcessSession::spawn(&spec, NewlineJsonFraming::default())
        .expect_err("invalid env name must fail before command spawn");

    assert!(
        error
            .to_string()
            .contains("invalid environment variable name"),
        "unexpected environment validation error: {error}"
    );

    let spec =
        ProcessSpec::new("this-command-must-not-be-spawned").env("VALID_ENV_NAME", "contains\0nul");
    let error = ProcessSession::spawn(&spec, NewlineJsonFraming::default())
        .expect_err("NUL env value must fail before command spawn");
    assert!(
        error.to_string().contains("contains a NUL byte"),
        "unexpected environment value error: {error}"
    );
    Ok(())
}

fn unlisted_parent_environment() -> Result<(String, String)> {
    env::vars()
        .find(|(name, _)| {
            name != "PROCESS_HOST_SCOPED" && !DEFAULT_ENV_ALLOWLIST.contains(&name.as_str())
        })
        .ok_or_else(|| anyhow!("test process has no environment outside the default allowlist"))
}

fn inspect_environment(
    session: &mut ProcessSession<NewlineJsonFraming>,
    names: &[&str],
) -> Result<Value> {
    session.request(
        "inspect_environment",
        json!({ "names": names }),
        SHORT_TIMEOUT,
    )
}

fn mock_spec(framing: &str) -> Result<ProcessSpec> {
    let exe = env::current_exe()?;
    let exe = exe
        .to_str()
        .ok_or_else(|| anyhow!("test binary path is not UTF-8"))?;
    Ok(ProcessSpec::new(exe).args(["__mock_child", framing]))
}

fn run_mock_child() -> Result<()> {
    match env::args().nth(2).as_deref() {
        Some("newline") => run_mock_child_with(NewlineJsonFraming::default()),
        Some("content-length") => run_mock_child_with(ContentLengthFraming::default()),
        Some(framing) => Err(anyhow!("unknown mock framing: {framing}")),
        None => Err(anyhow!("missing mock framing argument")),
    }
}

fn run_mock_child_with<F: Framing>(framing: F) -> Result<()> {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut reader = BufReader::new(stdin.lock());
    let mut writer = stdout.lock();

    while let Ok(message) = framing.read_frame(&mut reader) {
        if message.get("id").is_some() {
            handle_request(&framing, &mut writer, &message)?;
        } else {
            handle_notification(&framing, &mut writer, &message)?;
        }
    }
    Ok(())
}

fn handle_request<F: Framing, W: Write>(
    framing: &F,
    writer: &mut W,
    message: &Value,
) -> Result<()> {
    let id = message
        .get("id")
        .cloned()
        .ok_or_else(|| anyhow!("request missing id"))?;
    let method = message.get("method").and_then(Value::as_str).unwrap_or("");
    match method {
        "echo" => write_response(framing, writer, id, message["params"].clone()),
        "application_error" => write_error(
            framing,
            writer,
            id,
            "fixture workspace temporarily unavailable".into(),
        ),
        "pid" => write_response(framing, writer, id, json!(std::process::id())),
        "notify_then_echo" => {
            framing.write_frame(
                writer,
                &json!({
                    "jsonrpc": "2.0",
                    "method": "mock/during_request",
                    "params": { "buffered": true }
                }),
            )?;
            write_response(framing, writer, id, message["params"].clone())
        }
        "echo_then_exit" => {
            write_response(framing, writer, id, message["params"].clone())?;
            std::process::exit(if message["params"]["success"] == true {
                0
            } else {
                2
            });
        }
        "three_notifications_then_echo" => {
            for order in 1..=3 {
                framing.write_frame(
                    writer,
                    &json!({
                        "jsonrpc": "2.0",
                        "method": "mock/burst",
                        "params": { "order": order }
                    }),
                )?;
            }
            write_response(framing, writer, id, message["params"].clone())
        }
        "large_notifications_then_echo" => {
            framing.write_frame(writer, &large_notification(1))?;
            framing.write_frame(writer, &large_notification(2))?;
            write_response(framing, writer, id, message["params"].clone())
        }
        "inspect_environment" => {
            let names = message["params"]["names"]
                .as_array()
                .ok_or_else(|| anyhow!("inspect_environment requires names array"))?;
            let mut values = serde_json::Map::new();
            for name in names {
                let name = name
                    .as_str()
                    .ok_or_else(|| anyhow!("environment name must be a string"))?;
                values.insert(
                    name.to_owned(),
                    env::var(name).map(Value::String).unwrap_or(Value::Null),
                );
            }
            write_response(framing, writer, id, Value::Object(values))
        }
        "pause_then_echo" => {
            let delay_ms = message["params"]["delay_ms"].as_u64().unwrap_or(0);
            thread::sleep(Duration::from_millis(delay_ms));
            write_response(framing, writer, id, message["params"].clone())
        }
        "never_respond" => loop {
            std::thread::sleep(Duration::from_secs(60));
        },
        "exit" => std::process::exit(0),
        #[cfg(unix)]
        "spawn_descendant" => {
            let descendant = std::process::Command::new("sleep").arg("5").spawn()?;
            write_response(framing, writer, id, json!(descendant.id()))
        }
        other => write_error(framing, writer, id, format!("unknown method: {other}")),
    }
}

fn large_notification(order: u64) -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": "mock/large",
        "params": {
            "order": order,
            "payload": "x".repeat(256)
        }
    })
}

fn handle_notification<F: Framing, W: Write>(
    framing: &F,
    writer: &mut W,
    message: &Value,
) -> Result<()> {
    if message.get("method").and_then(Value::as_str) == Some("exit") {
        std::process::exit(0);
    }
    if message.get("method").and_then(Value::as_str) == Some("send_notifications") {
        if message["params"]["include_worker_request"] == true {
            framing.write_frame(
                writer,
                &json!({
                    "jsonrpc": "2.0", "id": "worker:1", "method": "mock/target",
                    "params": {"description": "ordinary worker request"}
                }),
            )?;
        }
        framing.write_frame(
            writer,
            &json!({
                "jsonrpc": "2.0",
                "method": "mock/other",
                "params": { "order": 1 }
            }),
        )?;
        framing.write_frame(
            writer,
            &json!({
                "jsonrpc": "2.0",
                "method": "mock/target",
                "params": { "order": 2 }
            }),
        )?;
    }
    Ok(())
}

fn write_response<F: Framing, W: Write>(
    framing: &F,
    writer: &mut W,
    id: Value,
    result: Value,
) -> Result<()> {
    framing.write_frame(
        writer,
        &json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": result,
        }),
    )
}

fn write_error<F: Framing, W: Write>(
    framing: &F,
    writer: &mut W,
    id: Value,
    message: String,
) -> Result<()> {
    framing.write_frame(
        writer,
        &json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": -32601, "message": message },
        }),
    )
}

// Exercises the actual transport/writer shutdown path, not a mirrored loop.
// The exact load/revision race is not forced by this lifecycle regression.
fn idle_transport_termination_joins_with_writer_clone_alive() -> Result<()> {
    let wake = ProcessWake::default();
    let mut transport = ProcessTransport::spawn_with_wake(
        &mock_spec("newline")?,
        NewlineJsonFraming::default(),
        ProcessTransportLimits::default(),
        wake.clone(),
    )?;
    // Keep the data/control senders connected throughout terminate's join:
    // channel disconnection must not accidentally rescue an idle writer.
    let writer = transport.frame_writer();
    // Reap the real mock child before the bounded join probe. If that probe
    // fails, it cannot leave a live fixture process waiting for stdin.
    transport.lifecycle().terminate()?;
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let shutdown = thread::spawn(move || {
        let result = transport.terminate();
        let revision = wake.revision();
        drop(transport);
        let _ = done_tx.send((result, revision, wake.revision()));
    });
    let (result, before_drop, after_drop) = done_rx
        .recv_timeout(Duration::from_secs(3))
        .map_err(|error| anyhow!("idle transport shutdown did not finish: {error}"))?;
    result?;
    assert_eq!(
        before_drop, after_drop,
        "already joined transport woke again"
    );
    shutdown
        .join()
        .map_err(|_| anyhow!("idle shutdown thread panicked"))?;
    assert!(writer.queue_frame(json!({"after": "shutdown"})).is_err());
    // The watchdog bounds this test's wait, not reclamation of a failed writer
    // or its joining thread. Run this target under an outer process timeout.
    Ok(())
}

#[cfg(unix)]
#[derive(Clone)]
struct GatedWriteCompletion {
    flushed: std::sync::mpsc::Sender<()>,
    finish: Arc<std::sync::Mutex<Option<std::sync::mpsc::Receiver<()>>>>,
    panic_after_flush: bool,
}

#[cfg(unix)]
impl Framing for GatedWriteCompletion {
    fn write_frame<W: Write>(&self, writer: &mut W, message: &Value) -> Result<()> {
        NewlineJsonFraming::default().write_frame(writer, message)?;
        let finish = self.finish.lock().unwrap().take();
        if let Some(finish) = finish {
            self.flushed.send(())?;
            finish.recv_timeout(Duration::from_secs(2))?;
        }
        assert!(!self.panic_after_flush, "ordinary test writer unwinding");
        Ok(())
    }

    fn read_frame<R: io::BufRead>(&self, reader: &mut R) -> Result<Value> {
        NewlineJsonFraming::default().read_frame(reader)
    }
}

#[cfg(unix)]
fn outbound_one_shot(exit: &str, panic_after_flush: bool) -> Result<()> {
    let spec = ProcessSpec::new("python3").args([
        "-c",
        "import json, sys\nframe=json.loads(sys.stdin.buffer.readline())\nsys.exit(int(sys.argv[1]) if frame.get('text') == 'normal write' else 3)",
        exit,
    ]);
    let (flush_tx, flush_rx) = std::sync::mpsc::channel();
    let (finish_tx, finish_rx) = std::sync::mpsc::channel();
    let mut transport = ProcessTransport::spawn(
        &spec,
        GatedWriteCompletion {
            flushed: flush_tx,
            finish: Arc::new(std::sync::Mutex::new(Some(finish_rx))),
            panic_after_flush,
        },
    )?;
    let writer = transport.frame_writer();
    let dispatched = writer.queue_frame(json!({"text": "normal write"}))?;
    flush_rx.recv_timeout(Duration::from_secs(1))?;
    let child_exit = transport
        .lifecycle()
        .wait_for_exit(Duration::from_secs(1))?
        .ok_or_else(|| anyhow!("one-shot child did not exit"))?;
    // A later write cannot start after exit. It must not replace the already
    // flushed dispatch's own outcome.
    let late_queue = writer.queue_frame(json!({"text": "another write"}));
    let early_wait = dispatched.wait_timeout(Duration::ZERO);
    finish_tx.send(())?;
    assert_eq!(child_exit.code(), Some(exit.parse()?));
    assert!(matches!(
        late_queue,
        Err(SendFrameError::WriterStopped { .. })
    ));
    if panic_after_flush {
        assert!(matches!(
            dispatched.wait_timeout(SHORT_TIMEOUT),
            Some(Err(SendFrameError::WriterStopped { .. }))
        ));
        assert!(
            transport
                .terminate()
                .unwrap_err()
                .to_string()
                .contains("writer thread panicked")
        );
        return Ok(());
    }
    if child_exit.success() {
        assert_eq!(
            early_wait, None,
            "clean exit must not override a claimed write"
        );
        assert_eq!(dispatched.wait_timeout(SHORT_TIMEOUT), Some(Ok(())));
    } else {
        assert!(matches!(
            early_wait,
            Some(Err(SendFrameError::WriterStopped { .. }))
        ));
    }
    transport.terminate()?;
    Ok(())
}

#[cfg(unix)]
fn clean_child_exit_keeps_claimed_write_completion() -> Result<()> {
    outbound_one_shot("0", false)
}

#[cfg(unix)]
fn abnormal_child_exit_still_interrupts_claimed_write_wait() -> Result<()> {
    outbound_one_shot("2", false)
}

#[cfg(unix)]
fn abandoned_writer_completion_does_not_wait_for_dead_writer() -> Result<()> {
    outbound_one_shot("0", true)
}

fn request_deadline_covers_blocked_stdin() -> Result<()> {
    let spec = ProcessSpec::new("python3").args(["-c", "import time; time.sleep(30)"]);
    let mut session = ProcessSession::spawn(&spec, NewlineJsonFraming::default())?;
    let started = Instant::now();
    let error = session
        .request(
            "large",
            json!({"data":"x".repeat(512 * 1024)}),
            Duration::from_millis(100),
        )
        .expect_err("stdin must not bypass request deadline");
    assert!(error.to_string().contains("accept request"), "{error:#}");
    assert!(started.elapsed() < Duration::from_secs(3));
    Ok(())
}
