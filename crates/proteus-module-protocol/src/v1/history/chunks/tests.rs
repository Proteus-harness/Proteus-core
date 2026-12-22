use super::*;

const LIMIT: usize = 1024;

fn rows() -> Value {
    json!(
        (0..40)
            .map(|i| json!({"id":i,"text":"я🦀\n\"\\".repeat(16)}))
            .collect::<Vec<_>>()
    )
}

fn batch(frame: Value) -> Vec<Value> {
    let Outgoing::Batch(parts) = split(frame, LIMIT).unwrap() else {
        panic!("expected chunks")
    };
    let mut bytes = vec![];
    parts.write_to(&mut bytes).unwrap();
    serde_json::Deserializer::from_slice(&bytes)
        .into_iter()
        .map(Result::unwrap)
        .collect()
}

#[test]
fn already_paged_rpc_stays_inline_only_when_bounded_and_within_peer_limit() {
    let text = "я\n".repeat(TARGET / 2);
    let rows = json!([{"text":text}]);
    for frame in [
        json!({"id":"h:1:1","method":"hook.invoke","params":{"params":{"prime_history":{"messages":rows}}}}),
        json!({"id":"h:1:2","result":{"resume_page":{},"state":{"conversation":{"messages":rows}}}}),
        json!({"id":"h:1:3","result":{"resume_page":{},"conversation":{"messages":rows}}}),
    ] {
        let size = bytes(&frame);
        assert!(size > TARGET);
        assert!(
            matches!(split(frame.clone(), size + 1).unwrap(), Outgoing::Single(v) if v == frame)
        );
        assert!(matches!(split(frame, size).unwrap(), Outgoing::Batch(_)));
    }
    let ordinary = json!({"id":"h:1:4","result":{"conversation":{"messages":rows}}});
    let oversized = json!({"id":"h:1:5","result":{"resume_page":{},"conversation":{"messages":["x".repeat(INLINE_PAGE)]}}});
    let dense = json!({"id":"h:1:6","result":{"resume_page":{},"conversation":{"messages":vec![0; INLINE_PAGE / 16]}}});
    for frame in [ordinary, oversized, dense] {
        assert!(matches!(
            split(frame, INLINE_PAGE * 2).unwrap(),
            Outgoing::Batch(_)
        ));
    }
}

#[test]
fn canceled_reply_discards_spool_and_drains_without_publishing_a_partial_array() -> Result<()> {
    let original = json!({"jsonrpc":"2.0","id":"h:1:6","result":{"messages":rows()}});
    let parts = batch(original.clone());
    let mut incoming = Receiver::default();
    assert!(incoming.receive(parts[0].clone())?.is_none());
    assert!(incoming.spool.is_some());
    incoming.cancel("h:1:9");
    assert!(incoming.spool.is_some());
    incoming.cancel("h:1:6");
    let mut result = None;
    for frame in parts.iter().skip(1) {
        assert!(incoming.spool.is_none());
        assert!(result.is_none());
        result = incoming.receive(frame.clone())?;
    }
    assert_eq!(
        result,
        Some(json!({"jsonrpc":"2.0","id":"h:1:6","result":null}))
    );
    incoming.finish()?;
    for frame in parts {
        result = incoming.receive(frame)?;
    }
    assert_eq!(result, Some(original));
    assert!(incoming.spool.is_none());
    Ok(())
}

#[cfg(feature = "host")]
#[test]
fn one_frame_receive_window_resumes_and_preserves_a_fragmented_utf8_row() -> Result<()> {
    use proteus_process_host::{
        BatchBudget, NewlineJsonFraming, ProcessFrameLane, ProcessSpec, ProcessTransport,
        ProcessTransportLimits, ReceiveLimits,
    };
    use std::time::Duration;
    let limit = 32 * 1024;
    let mut transport = ProcessTransport::spawn_with_limits(
        &ProcessSpec::new("python3").args(["-c", "import sys\nfor line in sys.stdin.buffer:\n sys.stdout.buffer.write(line)\n sys.stdout.buffer.flush()"]),
        NewlineJsonFraming::new(limit),
        ProcessTransportLimits::new(ReceiveLimits::new(1, limit), 1).with_receive_backpressure(),
    )?;
    let original = json!({"jsonrpc":"2.0","id":"h:2:1","method":"run","params":{"params":{"history":[{"id":"tool","text":"Ж🦀\n".repeat(90_000)}]}}});
    let Outgoing::Batch(batch) = split(original.clone(), limit).unwrap() else {
        panic!("expected batch")
    };
    let (file, bytes) = batch.into_parts();
    let dispatch = transport.queue_json_lines(
        file,
        bytes,
        ProcessFrameLane::Data,
        &BatchBudget::new(bytes),
    )?;
    let mut receiver = Receiver::default();
    loop {
        let part = transport.recv_frame(Duration::from_secs(5))?;
        if let Some(frame) = receiver.receive(part)? {
            assert_eq!(frame, original);
            break;
        }
    }
    dispatch.wait()?;
    receiver.finish()?;
    transport.terminate()
}

#[cfg(feature = "host")]
#[test]
fn canceled_queued_spool_returns_byte_credit_behind_a_blocked_pipe() -> Result<()> {
    use proteus_process_host::{
        BatchBudget, NewlineJsonFraming, ProcessFrameLane, ProcessSpec, ProcessTransport,
        SendFrameError,
    };
    use std::time::{Duration, Instant};
    let mut transport = ProcessTransport::spawn(
        &ProcessSpec::new("python3").args([
            "-c",
            "import sys\nsys.stdin.buffer.read(1)\nimport time\ntime.sleep(10)",
        ]),
        NewlineJsonFraming::default(),
    )?;
    let barrier = transport
        .frame_writer()
        .queue_frame(json!({"data":"X".repeat(2 * 1024 * 1024)}))?;
    let deadline = Instant::now() + Duration::from_secs(3);
    while !barrier.is_started() && Instant::now() < deadline {
        std::thread::yield_now();
    }
    assert!(barrier.is_started() && !barrier.is_written());
    let staged = || {
        let frame = json!({"jsonrpc":"2.0","id":"h:1:7","method":"run","params":{"params":{"history":rows()}}});
        let Outgoing::Batch(batch) = split(frame, LIMIT).unwrap() else {
            panic!("expected batch")
        };
        batch.into_parts()
    };
    let (file, bytes) = staged();
    let budget = BatchBudget::new(bytes);
    let queued = transport.queue_json_lines(file, bytes, ProcessFrameLane::Data, &budget)?;
    assert!(matches!(
        transport.queue_json_lines(staged().0, bytes, ProcessFrameLane::Data, &budget),
        Err(SendFrameError::QueueBytesFull { .. })
    ));
    assert!(queued.cancel_before_write());
    assert_eq!(queued.wait(), Err(SendFrameError::CanceledBeforeWrite));
    let replacement =
        transport.queue_json_lines(staged().0, bytes, ProcessFrameLane::Data, &budget)?;
    assert!(replacement.cancel_before_write());
    transport.terminate()
}

fn round_trip(frame: Value) -> Result<()> {
    let mut receiver = Receiver::default();
    let parts = batch(frame.clone());
    let last = parts.len() - 1;
    assert!(last > 1);
    for (i, part) in parts.into_iter().enumerate() {
        let line = serde_json::to_vec(&part)?;
        assert!(line.len() < LIMIT);
        let result = receiver.receive(serde_json::from_slice(&line)?)?;
        if i == last {
            assert_eq!(result.as_ref(), Some(&frame));
        } else {
            assert_eq!(result, None);
        }
    }
    receiver.finish()
}

#[test]
fn paging_weight_precheck_keeps_the_exact_threshold() {
    fn reference_weight(value: &Value) -> usize {
        32 + match value {
            Value::String(text) => text.len(),
            Value::Array(items) => items.iter().map(reference_weight).sum(),
            Value::Object(fields) => fields
                .iter()
                .map(|(name, value)| 96 + name.len() + reference_weight(value))
                .sum(),
            _ => 0,
        }
    }

    let samples = [
        Value::Null,
        json!(42),
        json!([]),
        json!({}),
        json!(""),
        json!("я🦀\n\"\\"),
        json!([false, 7.5, null, {}, [], "", {"текст": "слово"}]),
        json!({"quote": [{"пусто": ""}, []], "part": {"content": "🦀".repeat(300)}}),
        rows(),
    ];
    for value in samples {
        let expected = reference_weight(&value);
        assert_eq!(weight(&value), expected);
        for cap in 0..=expected + 2 {
            assert_eq!(weight_below(&value, cap), expected < cap, "cap={cap}");
        }
    }
}

#[test]
fn multiple_arrays_delta_seeds_and_large_utf8_rows_preserve_exact_order() -> Result<()> {
    let rows = rows();
    let big = json!([{"id":1,"text":"\u{0001}🦀\"\\".repeat(1234)},null,{},"𐀀".repeat(513)]);
    round_trip(
        json!({"jsonrpc":"2.0","id":"h:1:2","method":"hook.invoke","params":{"params":{"event":{
            "input":{"messages":{"history_seed":rows}}, "output":{"messages":big}
        }}}}),
    )?;
    for method in ["host.model.complete", "host.model.stream.start", "stream"] {
        round_trip(
            json!({"jsonrpc":"2.0","id":"m:1:3","method":method,"params":{"params":{"request":{
                "messages":{"history_base":"h:1:2","spans":[[0,0,1]],"added":rows}
            }}}}),
        )?;
    }
    round_trip(
        json!({"jsonrpc":"2.0","id":"m:1:4","method":"host.context.prepare","params":{"params":{"input":{"messages":rows}}}}),
    )?;
    for result in [
        json!({"output":{"messages":big}}),
        json!({"state":{"conversation":{"messages":rows}}}),
        json!({"history":{"history_replacement":rows,"new_messages":big},"messages":rows}),
        json!({"result":{"output":{"messages":rows}}}),
    ] {
        round_trip(json!({"jsonrpc":"2.0","id":"m:1:5","result":result}))?;
    }
    Ok(())
}

#[test]
fn newline_is_in_budget_and_unrelated_payloads_do_not_gain_multipart_framing() {
    let frame =
        json!({"jsonrpc":"2.0","id":"h:3:7","method":"run","params":{"params":{"history":rows()}}});
    let size = serde_json::to_vec(&frame).unwrap().len();
    assert!(matches!(split(frame.clone(), size+1), Ok(Outgoing::Single(value)) if value==frame));
    assert!(matches!(split(frame, size), Ok(Outgoing::Batch(_))));
    let cache = json!({"jsonrpc":"2.0","id":"h:3:8","method":"execute","params":{"params":{"value":{"messages":rows()}}}});
    assert!(matches!(split(cache, LIMIT), Ok(Outgoing::Single(_))));
    let oversized_task = json!({"jsonrpc":"2.0","id":"h:3:9","method":"run","params":{"params":{"task":"x".repeat(LIMIT),"history":rows()}}});
    assert!(split(oversized_task, LIMIT).is_err());
}

#[test]
fn reject_missing_duplicate_mixed_or_reordered_parts_before_dispatch() -> Result<()> {
    let parts = batch(
        json!({"jsonrpc":"2.0","id":"h:1:8","result":{"messages":rows(),"output":{"messages":rows()}}}),
    );
    let mut partial = Receiver::default();
    assert!(partial.receive(parts[0].clone())?.is_none());
    assert!(partial.finish().is_err());
    for mutation in 0..10 {
        let mut bad = parts.clone();
        match mutation {
            0 => bad.swap(1, 2),
            1 => bad.insert(1, parts[0].clone()),
            2 => bad[1]["params"]["id"] = json!("h:1:9"),
            3 => bad.last_mut().unwrap()["id"] = json!("h:2:8"),
            4 => bad[1]["params"]["offset"] = json!(u64::MAX),
            5 => bad.last_mut().unwrap()["result"]["messages"]["history_chunks"] = json!(1),
            6 => bad.retain(|p| p["params"]["field"] != 0),
            7 => bad = vec![bad.pop().unwrap()],
            8 => bad[1]["params"]["rows"] = json!([]),
            _ => bad[0]["params"]["rows"] = json!({"start":0,"total":u64::MAX,"text":"a"}),
        }
        let mut receiver = Receiver::default();
        let result = bad.into_iter().try_for_each(|frame| -> Result<()> {
            assert!(
                receiver.receive(frame)?.is_none(),
                "partial result {mutation}"
            );
            Ok(())
        });
        assert!(result.is_err(), "mutation {mutation}");
    }
    Ok(())
}

#[test]
fn receive_part_moves_existing_storage_rows_and_nested_arrays() -> Result<()> {
    let payload = json!([
        {"entry": {"payload": {"messages":[{"parts":[{"text":"новая строка 🦀"}]}]}}},
        {"entry": {"payload": {"messages":[{"parts":[{"text":"second"}]}]}}}
    ]);
    let array = payload.as_array().unwrap().as_ptr();
    let nested = payload
        .pointer("/0/entry/payload/messages/0/parts")
        .unwrap()
        .as_array()
        .unwrap()
        .as_ptr();
    let frame = part("m:1:2", 14, 17, payload);
    let mut frame = frame;
    let parsed = Part::from_frame_params(frame["params"].take())?;
    assert_eq!(
        (parsed.id.as_str(), parsed.field, parsed.offset),
        ("m:1:2", 14, 17)
    );
    assert_eq!(parsed.rows.as_array().unwrap().as_ptr(), array);
    assert_eq!(
        parsed
            .rows
            .pointer("/0/entry/payload/messages/0/parts")
            .unwrap()
            .as_array()
            .unwrap()
            .as_ptr(),
        nested,
    );

    round_trip(json!({
        "jsonrpc":"2.0",
        "id":"m:1:2",
        "result":{"projection":{"state":{"conversation":{"messages":rows()}}}}
    }))
}

#[test]
fn receive_part_preserves_strict_serde_results_for_noncanonical_headers() {
    let examples = [
        json!({"id":"m:1:2","field":1,"offset":2,"rows":[{"text":"готово"}]}),
        json!({"id":"m:1:2","field":u32::MAX as u64 + 1,"offset":0,"rows":[]}),
        json!({"id":"m:1:2","field":1.0,"offset":2,"rows":[]}),
        json!({"id":"m:1:2","field":"1","offset":2,"rows":[]}),
        json!({"id":"m:1:2","field":1,"offset":null,"rows":[]}),
        json!({"id":"m:1:2","field":1,"offset":2,"row":[]}),
        json!({"id":"m:1:2","field":1,"offset":2,"rows":[],"comment":"typo"}),
        json!({"id":"m:1:2","field":1,"offset":2,"rows":{"start":0,"total":4,"text":"null"}}),
        json!({"field":1,"offset":0,"rows":[]}),
        json!(null),
    ];
    for value in examples {
        let stock = serde_json::from_value::<Part>(value.clone());
        let candidate = Part::from_frame_params(value);
        match (stock, candidate) {
            (Ok(old), Ok(new)) => assert_eq!(
                (old.id, old.field, old.offset, old.rows),
                (new.id, new.field, new.offset, new.rows),
            ),
            (Err(old), Err(new)) => assert_eq!(old.to_string(), new.to_string()),
            _ => panic!("Part decoding disagreed with the stock decoder"),
        }
    }
}
